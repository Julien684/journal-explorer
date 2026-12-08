//! Journal Explorer — explorateur de journaux Linux (Qt6 / qtrs).
//!
//! Trois onglets : **Journal système**, **Analyse du démarrage**,
//! **Logs Docker**. Options explicites et activables, filtre libre,
//! filtre erreurs/avertissements, accès root via sudo.
//!
//! Modèle qtrs (cf. compétence `rust-qtrs-qt6-gui` et l'application de
//! référence `btrfsmgr-gui`) :
//! - les widgets « à état » (tableaux, zones de texte) sont gardés en
//!   `Rc<RefCell<..>>`, marqués `set_has_parent()` et placés dans des
//!   `ScrollArea` (qui prennent une référence, pas la propriété) ;
//! - les champs de formulaire sont lus via leurs pointeurs C++ (`qtrs::ffi`) ;
//! - les boutons sont créés APRÈS `Ui` et capturent un `Weak<Ui>` ;
//! - tous les layouts sont conservés vivants dans un `Vec<Box<dyn Any>>`
//!   (un layout droppé supprime le QLayout C++ et laisse ses enfants sans
//!   géométrie) ;
//! - `central.set_has_parent()` est obligatoire avant `set_central_widget`
//!   (sinon SIGSEGV au premier rendu) ;
//! - les commandes longues tournent dans des threads (`worker.rs`) et
//!   notifient via un canal `mpsc` pompé par un `QTimer`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

use cxx::let_cxx_string;
use qtrs::ffi;
use qtrs::{
    Application, AsWidget, CheckBox, ComboBox, GroupBox, HBoxLayout, Label, LineEdit, MainWindow,
    PlainTextEdit, PushButton, ScrollArea, Spacer, SpacerExt, SpinBox, TabWidget, TableWidget,
    Timer, VBoxLayout, Widget,
};

mod boot;
mod docker;
mod journal;
mod worker;

use boot::BootReport;
use docker::Container;
use journal::{JournalEntry, JournalOpts, Level, Scope};
use worker::UiMsg;

// ---------------------------------------------------------------------------
// Helpers UI (lecture/écriture via pointeurs C++ bruts)
// ---------------------------------------------------------------------------

fn line(p: *mut ffi::QLineEdit) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe { ffi::QLineEdit_text(p) }
}

fn combo(p: *mut ffi::QComboBox) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe { ffi::QComboBox_currentText(p) }
}

fn spin(p: *mut ffi::QSpinBox) -> i32 {
    if p.is_null() {
        return 0;
    }
    unsafe { ffi::QSpinBox_value(p) }
}

fn checked(p: *mut ffi::QCheckBox) -> bool {
    if p.is_null() {
        return false;
    }
    unsafe { ffi::QCheckBox_isChecked(p) }
}

fn set_label(p: *mut ffi::QLabel, text: &str) {
    if p.is_null() {
        return;
    }
    let_cxx_string!(c = text);
    unsafe { ffi::QLabel_setText(p, &c) };
}

fn set_enabled(p: *mut ffi::QWidget, enabled: bool) {
    if p.is_null() {
        return;
    }
    unsafe { ffi::QWidget_setEnabled(p, enabled) };
}

/// Tooltips : `set_tooltip` n'existe que sur le type concret `Widget`, pas sur
/// `LineEdit`/`ComboBox`/`CheckBox` ; on passe donc par le FFI `QWidget`.
fn set_tooltip(w: &dyn AsWidget, tip: &str) {
    let_cxx_string!(c = tip);
    unsafe { ffi::QWidget_setToolTip(w.widget_ptr(), &c) };
}

fn set_text_edit(p: &Rc<RefCell<PlainTextEdit>>, text: &str) {
    p.borrow().set_plain_text(text);
}

/// Libellé d'un conteneur Docker pour la combo.
fn docker_label(c: &Container) -> String {
    docker::container_label(c)
}

// ---------------------------------------------------------------------------
// État de l'interface
// ---------------------------------------------------------------------------

struct Ui {
    tx: Sender<UiMsg>,
    rx: Receiver<UiMsg>,

    // --- onglet journal ---
    j_table: Rc<RefCell<TableWidget>>,
    j_rows: RefCell<Vec<JournalEntry>>,
    j_detail: Rc<RefCell<PlainTextEdit>>,
    j_count: Cell<*mut ffi::QLabel>,
    f_scope: *mut ffi::QComboBox,
    f_level: *mut ffi::QComboBox,
    f_lines: *mut ffi::QSpinBox,
    f_filter: *mut ffi::QLineEdit,
    f_unit: *mut ffi::QComboBox,
    f_sudo: *mut ffi::QCheckBox,
    f_follow: *mut ffi::QCheckBox,
    b_load: Cell<*mut ffi::QWidget>,
    b_stop: Cell<*mut ffi::QWidget>,
    // suivi en temps réel
    follow_stop: Rc<RefCell<Option<Arc<AtomicBool>>>>,
    follow_slot: Rc<RefCell<Option<Arc<Mutex<Option<std::process::Child>>>>>>,

    // --- onglet démarrage ---
    boot_summary: *mut ffi::QLabel,
    boot_blame_table: Rc<RefCell<TableWidget>>,
    boot_chain: Rc<RefCell<PlainTextEdit>>,
    boot_failed: Rc<RefCell<PlainTextEdit>>,
    boot_sudo: *mut ffi::QCheckBox,

    // --- onglet docker ---
    d_combo: *mut ffi::QComboBox,
    d_containers: Rc<RefCell<Vec<Container>>>,
    d_tail: *mut ffi::QSpinBox,
    d_timestamps: *mut ffi::QCheckBox,
    d_previous: *mut ffi::QCheckBox,
    d_sudo: *mut ffi::QCheckBox,
    d_logs: Rc<RefCell<PlainTextEdit>>,
    d_status: Cell<*mut ffi::QLabel>,

    // --- global ---
    status: *mut ffi::QLabel,
    pw_sudo: Cell<*mut ffi::QLineEdit>,
}

impl Ui {
    fn set_status(&self, text: &str) {
        set_label(self.status, text);
    }

    /// Options courantes de l'onglet journal, lues depuis les champs.
    fn current_options(&self) -> JournalOpts {
        let scope = match combo(self.f_scope).as_str() {
            "Noyau uniquement" => Scope::Kernel,
            "Session utilisateur" => Scope::User,
            _ => Scope::System,
        };
        let level = match combo(self.f_level).as_str() {
            "Erreurs et avertissements" => Level::ErrWarn,
            "Erreurs uniquement" => Level::ErrOnly,
            _ => Level::All,
        };
        JournalOpts {
            scope,
            level,
            lines: spin(self.f_lines).clamp(50, 20000),
            free_text: line(self.f_filter),
            unit: combo(self.f_unit).trim().to_string(),
            sudo: checked(self.f_sudo),
            follow: checked(self.f_follow),
        }
    }

    /// Mot de passe sudo si l'option root est activée.
    /// `Err(message)` si sudo est demandé mais qu'aucun mot de passe n'est saisi.
    fn sudo_password(&self, sudo: bool) -> Result<Option<String>, String> {
        if !sudo {
            return Ok(None);
        }
        let pw = line(self.pw_sudo.get());
        if pw.is_empty() {
            Err("Saisissez le mot de passe sudo (champ « Mot de passe sudo » en haut) ou décochez « Accès root ».".to_string())
        } else {
            Ok(Some(pw))
        }
    }

    /// Mot de passe saisi dans l'en-tête, s'il est non vide.
    ///
    /// Sert à l'élévation automatique de Docker : si `docker` répond
    /// `permission denied`, le worker réessaie avec sudo en réutilisant ce mot
    /// de passe, sans que l'utilisateur ait eu à cocher « sudo » d'abord.
    fn header_password(&self) -> Option<String> {
        let pw = line(self.pw_sudo.get());
        if pw.trim().is_empty() {
            None
        } else {
            Some(pw)
        }
    }

    fn rebuild_journal_table(&self) {
        let entries = self.j_rows.borrow();
        let table = self.j_table.borrow();
        table.set_row_count(0);
        table.set_row_count(entries.len() as i32);
        for (i, e) in entries.iter().enumerate() {
            let i = i as i32;
            table.set_item(i, 0, &e.time);
            table.set_item(i, 1, &e.priority_label);
            table.set_item(i, 2, &e.unit_or_ident());
            table.set_item(i, 3, &journal::truncate(&e.message, 160));
        }
    }

    fn fill_journal_table(&self, entries: Vec<JournalEntry>) {
        let n = entries.len();
        *self.j_rows.borrow_mut() = entries;
        self.rebuild_journal_table();
        set_label(
            self.j_count.get(),
            &format!("{n} entrée(s) affichée(s)"),
        );
        set_text_edit(&self.j_detail, "Sélectionnez une ligne pour voir le détail.");
    }

    fn append_journal_line(&self, e: &JournalEntry) {
        let row_count = {
            let mut rows = self.j_rows.borrow_mut();
            rows.push(e.clone());
            rows.len() as i32
        };
        {
            let table = self.j_table.borrow();
            table.set_row_count(row_count);
            let i = row_count - 1;
            table.set_item(i, 0, &e.time);
            table.set_item(i, 1, &e.priority_label);
            table.set_item(i, 2, &e.unit_or_ident());
            table.set_item(i, 3, &journal::truncate(&e.message, 160));
        }
        set_label(self.j_count.get(), &format!("{row_count} entrée(s) (suivi)"));
    }

    fn show_detail(&self, row: i32) {
        if row < 0 {
            return;
        }
        let rows = self.j_rows.borrow();
        if let Some(e) = rows.get(row as usize) {
            set_text_edit(&self.j_detail, &e.full_detail());
        }
    }

    fn fill_boot(&self, report: &BootReport) {
        set_label(
            self.boot_summary,
            if report.time_summary.is_empty() {
                "Résumé du démarrage indisponible."
            } else {
                &report.time_summary
            },
        );
        // Tableau blame (30 unités les plus lentes).
        let top: Vec<&boot::BlameEntry> = report.blame.iter().take(30).collect();
        {
            let table = self.boot_blame_table.borrow();
            table.set_row_count(0);
            table.set_row_count(top.len() as i32);
            for (i, b) in top.iter().enumerate() {
                let i = i as i32;
                table.set_item(i, 0, &boot::format_duration_ms(b.duration_ms));
                table.set_item(i, 1, &b.unit);
            }
        }
        set_text_edit(
            &self.boot_chain,
            if report.critical_chain.trim().is_empty() {
                "Chaîne critique indisponible."
            } else {
                &report.critical_chain
            },
        );
        let mut failed = String::from("Aucune unité en échec. ✅\n");
        for f in &report.failed {
            failed.push_str(&format!("{}  [{}]  {}\n", f.unit, f.state, f.description));
        }
        if !report.error.is_empty() {
            failed.push_str(&format!("\n⚠ {}", report.error));
        }
        set_text_edit(&self.boot_failed, &failed);
        self.set_status("Analyse du démarrage terminée.");
    }

    fn handle_msg(&self, msg: UiMsg) {
        match msg {
            UiMsg::Error(e) => {
                self.set_status(&e);
                qtrs::messagebox::warning(None, "Erreur", &e);
            }
            UiMsg::JournalLoaded(entries) => {
                let n = entries.len();
                self.fill_journal_table(entries);
                set_text_edit(&self.j_detail, "Sélectionnez une ligne pour voir le détail.");
                self.set_status(&format!(
                    "{n} entrée(s) chargée(s). Niveau « {} », filtre « {} ».",
                    combo(self.f_level),
                    {
                        let ft = line(self.f_filter);
                        if ft.trim().is_empty() {
                            "aucun".to_string()
                        } else {
                            ft
                        }
                    }
                ));
            }
            UiMsg::JournalLine(e) => self.append_journal_line(&e),
            UiMsg::FollowStopped(reason) => {
                *self.follow_stop.borrow_mut() = None;
                *self.follow_slot.borrow_mut() = None;
                set_enabled(self.b_load.get(), true);
                set_enabled(self.b_stop.get(), false);
                if !self.f_follow.is_null() {
                    unsafe { ffi::QCheckBox_setChecked(self.f_follow, false) };
                }
                self.set_status(&reason);
            }
            UiMsg::UnitsLoaded(units) => {
                let n = units.len();
                if !self.f_unit.is_null() {
                    unsafe {
                        ffi::QComboBox_clear(self.f_unit);
                        for u in &units {
                            let_cxx_string!(c = u.as_str());
                            ffi::QComboBox_addItem(self.f_unit, &c);
                        }
                    }
                }
                self.set_status(&format!(
                    "{n} unités systemd disponibles (champ « Unité systemd »)."
                ));
            }
            UiMsg::BootLoaded(report) => self.fill_boot(&report),
            UiMsg::DockerContainers(cs) => {
                let n = cs.len();
                if !self.d_combo.is_null() {
                    unsafe {
                        ffi::QComboBox_clear(self.d_combo);
                        for c in &cs {
                            let_cxx_string!(c = docker_label(c).as_str());
                            ffi::QComboBox_addItem(self.d_combo, &c);
                        }
                    }
                }
                *self.d_containers.borrow_mut() = cs;
                self.set_status(&format!("{n} conteneur(s) listé(s)."));
            }
            UiMsg::DockerLogs(text) => {
                let lines = text.lines().count();
                set_text_edit(&self.d_logs, &text);
                set_label(
                    self.d_status.get(),
                    &format!("{lines} ligne(s) de logs."),
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Construction de l'interface
// ---------------------------------------------------------------------------

fn build_ui(tx: Sender<UiMsg>, rx: Receiver<UiMsg>) -> (MainWindow, Rc<Ui>, Vec<Box<dyn std::any::Any>>) {
    let window = MainWindow::new()
        .window_title("Journal Explorer — journaux du système Linux")
        .size(1180, 780)
        .build();

    // Les layouts doivent survivre à build_ui (voir en-tête du fichier).
    let mut layouts: Vec<Box<dyn std::any::Any>> = Vec::new();

    let mut central = Widget::new().build();
    // `set_central_widget` ne transfère PAS la propriété côté Rust : sans ce
    // drapeau, le wrapper détruit le QWidget central et la fenêtre garde un
    // pointeur mort (SIGSEGV au premier rendu).
    central.set_has_parent();
    let mut root_l = VBoxLayout::with_parent(&central);
    root_l.set_spacing(8);
    root_l.set_contents_margins(10, 8, 10, 8);

    // --- en-tête : titre + mot de passe sudo -------------------------------
    // Créé AVANT Ui (aucun bouton ici, donc pas besoin de `Weak<Ui>`) : le
    // pointeur du champ mot de passe est injecté dans le littéral `Ui`, et le
    // header est ajouté en TÊTE de `root_l` (avant les onglets).
    let header = Widget::new().parent(&central).build();
    let mut header_hl = HBoxLayout::with_parent(&header);
    header_hl.set_spacing(10);
    let title = Label::new("Journal Explorer").parent(&header).build();
    title.set_fixed_height(28);
    header_hl.add(title);
    header_hl.add_spacer(Spacer::horizontal_expanding());
    header_hl.add(Label::new("Mot de passe sudo :").parent(&header).build());
    let pw_ed = LineEdit::new("").echo_mode(2 /* Password */).parent(&header).build();
    pw_ed.set_fixed_width(200);
    set_tooltip(&pw_ed, "Utilisé par les options « Accès root (sudo) » des trois onglets.");
    let pw_sudo_ptr = pw_ed.widget_ptr() as *mut ffi::QLineEdit;
    header_hl.add(pw_ed);
    layouts.push(Box::new(header_hl));
    root_l.add(header);

    // --- widgets à état (onglet journal) -----------------------------------
    let j_table = Rc::new(RefCell::new(TableWidget::new(0, 4).build()));
    j_table.borrow_mut().set_has_parent();
    {
        let t = j_table.borrow();
        let hdrs = ["Horodatage", "Niveau", "Unité / processus", "Message"];
        t.set_horizontal_header_labels(&hdrs);
        t.set_selection_mode(0); // SingleSelection
        t.set_selection_behavior(1); // SelectRows
        t.set_column_width(0, 200);
        t.set_column_width(1, 90);
        t.set_column_width(2, 230);
        t.set_column_width(3, 560);
    }
    let j_detail = Rc::new(RefCell::new(PlainTextEdit::new().build()));
    j_detail.borrow_mut().set_has_parent();
    j_detail.borrow_mut().set_read_only(true);
    j_detail.borrow_mut().set_line_wrap_mode(1); // WidgetWidth

    // --- widgets à état (onglet démarrage) ---------------------------------
    let boot_blame_table = Rc::new(RefCell::new(TableWidget::new(0, 2).build()));
    boot_blame_table.borrow_mut().set_has_parent();
    {
        let t = boot_blame_table.borrow();
        let hdrs = ["Durée", "Unité"];
        t.set_horizontal_header_labels(&hdrs);
        t.set_selection_mode(0);
        t.set_selection_behavior(1);
        t.set_column_width(0, 130);
        t.set_column_width(1, 460);
    }
    let boot_chain = Rc::new(RefCell::new(PlainTextEdit::new().build()));
    boot_chain.borrow_mut().set_has_parent();
    boot_chain.borrow_mut().set_read_only(true);
    boot_chain.borrow_mut().set_line_wrap_mode(1);
    let boot_failed = Rc::new(RefCell::new(PlainTextEdit::new().build()));
    boot_failed.borrow_mut().set_has_parent();
    boot_failed.borrow_mut().set_read_only(true);
    boot_failed.borrow_mut().set_line_wrap_mode(1);

    // --- widgets à état (onglet docker) ------------------------------------
    let d_logs = Rc::new(RefCell::new(PlainTextEdit::new().build()));
    d_logs.borrow_mut().set_has_parent();
    d_logs.borrow_mut().set_read_only(true);
    d_logs.borrow_mut().set_line_wrap_mode(0); // NoWrap
    let d_containers: Rc<RefCell<Vec<Container>>> = Rc::new(RefCell::new(Vec::new()));

    // --- onglets ------------------------------------------------------------
    let mut tabs = TabWidget::new().parent(&central).build();

    // ===== Onglet 1 : Journal système ======================================
    let page_j = Widget::new().parent(&central).build();
    let mut v_j = VBoxLayout::with_parent(&page_j);
    v_j.set_spacing(8);

    let opts_box = GroupBox::new("Options").parent(&page_j).build();
    let mut v_opts = VBoxLayout::with_parent(&opts_box);
    v_opts.set_spacing(6);

    // Rangée 1 : portée, niveau, nombre de lignes.
    let jrow1 = Widget::new().parent(&opts_box).build();
    let mut jrow1_h = HBoxLayout::with_parent(&jrow1);
    jrow1_h.set_spacing(8);
    jrow1_h.add(Label::new("Portée :").parent(&jrow1).build());
    let scope_cb = ComboBox::new()
        .items(&["Tout le système", "Noyau uniquement", "Session utilisateur"])
        .parent(&jrow1)
        .build();
    scope_cb.set_fixed_width(180);
    let f_scope = scope_cb.widget_ptr() as *mut ffi::QComboBox;
    jrow1_h.add(scope_cb);
    jrow1_h.add_spacer(Spacer::horizontal(16));
    jrow1_h.add(Label::new("Niveau :").parent(&jrow1).build());
    let level_cb = ComboBox::new()
        .items(&["Tous les niveaux", "Erreurs et avertissements", "Erreurs uniquement"])
        .parent(&jrow1)
        .build();
    level_cb.set_fixed_width(230);
    let f_level = level_cb.widget_ptr() as *mut ffi::QComboBox;
    jrow1_h.add(level_cb);
    jrow1_h.add_spacer(Spacer::horizontal(16));
    jrow1_h.add(Label::new("Lignes :").parent(&jrow1).build());
    let lines_sp = SpinBox::new().range(50, 20000).value(1000).parent(&jrow1).build();
    lines_sp.set_fixed_width(90);
    let f_lines = lines_sp.widget_ptr() as *mut ffi::QSpinBox;
    jrow1_h.add(lines_sp);
    jrow1_h.add_spacer(Spacer::horizontal_expanding());

    // Rangée 2 : filtre libre + unité systemd (combo éditable).
    let jrow2 = Widget::new().parent(&opts_box).build();
    let mut jrow2_h = HBoxLayout::with_parent(&jrow2);
    jrow2_h.set_spacing(8);
    jrow2_h.add(Label::new("Filtre libre :").parent(&jrow2).build());
    let filter_ed = LineEdit::new("").parent(&jrow2).build();
    set_tooltip(&filter_ed, "Sous-chaîne recherchée (insensible à la casse) dans le message, l'unité, le processus…");
    let f_filter = filter_ed.widget_ptr() as *mut ffi::QLineEdit;
    jrow2_h.add(filter_ed);
    jrow2_h.add_spacer(Spacer::horizontal(16));
    jrow2_h.add(Label::new("Unité systemd :").parent(&jrow2).build());
    let unit_cb = ComboBox::new().editable(true).parent(&jrow2).build();
    unit_cb.set_fixed_width(240);
    set_tooltip(&unit_cb, "Tapez une unité ou cliquez sur « Lister les unités ».");
    let f_unit = unit_cb.widget_ptr() as *mut ffi::QComboBox;
    jrow2_h.add(unit_cb);
    jrow2_h.add_spacer(Spacer::horizontal_expanding());

    // Rangée 3 : cases à cocher sudo + suivi.
    let jrow3 = Widget::new().parent(&opts_box).build();
    let mut jrow3_h = HBoxLayout::with_parent(&jrow3);
    jrow3_h.set_spacing(8);
    let sudo_cb = CheckBox::new("Accès root (sudo)").parent(&jrow3).build();
    set_tooltip(&sudo_cb, "Lit le journal avec sudo (mot de passe saisi en haut de la fenêtre).");
    let f_sudo = sudo_cb.widget_ptr() as *mut ffi::QCheckBox;
    jrow3_h.add(sudo_cb);
    jrow3_h.add_spacer(Spacer::horizontal(16));
    let follow_cb = CheckBox::new("Suivi en temps réel (journalctl -f)").parent(&jrow3).build();
    set_tooltip(&follow_cb, "Affiche les nouvelles entrées au fur et à mesure.");
    let f_follow = follow_cb.widget_ptr() as *mut ffi::QCheckBox;
    jrow3_h.add(follow_cb);
    jrow3_h.add_spacer(Spacer::horizontal_expanding());

    // Rangée 4 : boutons (créés après Ui, ajoutés ici).
    let jrow4 = Widget::new().parent(&opts_box).build();
    let mut jrow4_h = HBoxLayout::with_parent(&jrow4);
    jrow4_h.set_spacing(8);

    v_opts.add(jrow1);
    v_opts.add(jrow2);
    v_opts.add(jrow3);
    v_opts.add(jrow4);
    v_j.add(opts_box);

    // Tableau des entrées.
    let j_scroll = ScrollArea::new().parent(&page_j).build();
    j_scroll.set_widget_resizable(true);
    j_scroll.set_widget(&*j_table.borrow());
    v_j.add(j_scroll);

    // Panneau de détail.
    v_j.add(Label::new("Détail de l'entrée sélectionnée :").parent(&page_j).build());
    let j_detail_scroll = ScrollArea::new().parent(&page_j).build();
    j_detail_scroll.set_widget_resizable(true);
    j_detail_scroll.set_widget(&*j_detail.borrow());
    j_detail_scroll.set_fixed_height(170);
    v_j.add(j_detail_scroll);

    // ===== Onglet 2 : Analyse du démarrage =================================
    let page_b = Widget::new().parent(&central).build();
    let mut v_boot = VBoxLayout::with_parent(&page_b);
    v_boot.set_spacing(8);

    let bootrow = Widget::new().parent(&page_b).build();
    let mut bootrow_h = HBoxLayout::with_parent(&bootrow);
    bootrow_h.set_spacing(8);
    let boot_sudo_cb = CheckBox::new("Analyser avec sudo").parent(&bootrow).build();
    let boot_sudo = boot_sudo_cb.widget_ptr() as *mut ffi::QCheckBox;
    bootrow_h.add(boot_sudo_cb);
    bootrow_h.add_spacer(Spacer::horizontal_expanding());
    v_boot.add(bootrow);

    let boot_summary_lbl = Label::new("Cliquez sur « Analyser le démarrage ».").parent(&page_b).build();
    boot_summary_lbl.set_fixed_height(24);
    let boot_summary = boot_summary_lbl.widget_ptr() as *mut ffi::QLabel;
    v_boot.add(boot_summary_lbl);

    let blame_box = GroupBox::new("Unités les plus lentes (systemd-analyze blame)").parent(&page_b).build();
    let mut v_blame = VBoxLayout::with_parent(&blame_box);
    v_blame.set_spacing(6);
    let blame_scroll = ScrollArea::new().parent(&blame_box).build();
    blame_scroll.set_widget_resizable(true);
    blame_scroll.set_widget(&*boot_blame_table.borrow());
    blame_scroll.set_fixed_height(230);
    v_blame.add(blame_scroll);
    v_boot.add(blame_box);

    let chain_box = GroupBox::new("Chaîne critique (systemd-analyze critical-chain)").parent(&page_b).build();
    let mut v_chain = VBoxLayout::with_parent(&chain_box);
    v_chain.set_spacing(6);
    let chain_scroll = ScrollArea::new().parent(&chain_box).build();
    chain_scroll.set_widget_resizable(true);
    chain_scroll.set_widget(&*boot_chain.borrow());
    chain_scroll.set_fixed_height(140);
    v_chain.add(chain_scroll);
    v_boot.add(chain_box);

    let failed_box = GroupBox::new("Unités en échec (systemctl --failed)").parent(&page_b).build();
    let mut v_failed = VBoxLayout::with_parent(&failed_box);
    v_failed.set_spacing(6);
    let failed_scroll = ScrollArea::new().parent(&failed_box).build();
    failed_scroll.set_widget_resizable(true);
    failed_scroll.set_widget(&*boot_failed.borrow());
    failed_scroll.set_fixed_height(120);
    v_failed.add(failed_scroll);
    v_boot.add(failed_box);

    // ===== Onglet 3 : Logs Docker =========================================
    let page_d = Widget::new().parent(&central).build();
    let mut v_d = VBoxLayout::with_parent(&page_d);
    v_d.set_spacing(8);

    let d_opts = GroupBox::new("Options").parent(&page_d).build();
    let mut v_dopts = VBoxLayout::with_parent(&d_opts);
    v_dopts.set_spacing(6);

    let drow1 = Widget::new().parent(&d_opts).build();
    let mut drow1_h = HBoxLayout::with_parent(&drow1);
    drow1_h.set_spacing(8);
    drow1_h.add(Label::new("Conteneur :").parent(&drow1).build());
    let d_combo_cb = ComboBox::new().parent(&drow1).build();
    d_combo_cb.set_fixed_width(430);
    let d_combo = d_combo_cb.widget_ptr() as *mut ffi::QComboBox;
    drow1_h.add(d_combo_cb);
    // Bouton « Actualiser la liste » + spacer ajoutés après Ui.

    let drow2 = Widget::new().parent(&d_opts).build();
    let mut drow2_h = HBoxLayout::with_parent(&drow2);
    drow2_h.set_spacing(8);
    drow2_h.add(Label::new("Lignes :").parent(&drow2).build());
    let d_tail_sp = SpinBox::new().range(10, 5000).value(200).parent(&drow2).build();
    d_tail_sp.set_fixed_width(90);
    let d_tail = d_tail_sp.widget_ptr() as *mut ffi::QSpinBox;
    drow2_h.add(d_tail_sp);
    let d_ts_cb = CheckBox::new("Horodatage").parent(&drow2).build();
    let d_timestamps = d_ts_cb.widget_ptr() as *mut ffi::QCheckBox;
    drow2_h.add(d_ts_cb);
    let d_prev_cb = CheckBox::new("Conteneur précédent").parent(&drow2).build();
    set_tooltip(&d_prev_cb, "Logs du conteneur précédent (si redémarré).");
    let d_previous = d_prev_cb.widget_ptr() as *mut ffi::QCheckBox;
    drow2_h.add(d_prev_cb);
    let d_sudo_cb = CheckBox::new("sudo").parent(&drow2).build();
    let d_sudo = d_sudo_cb.widget_ptr() as *mut ffi::QCheckBox;
    drow2_h.add(d_sudo_cb);
    drow2_h.add_spacer(Spacer::horizontal_expanding());

    let drow3 = Widget::new().parent(&d_opts).build();
    let mut drow3_h = HBoxLayout::with_parent(&drow3);
    drow3_h.set_spacing(8);
    // Bouton « Charger les logs » + label de statut ajoutés après Ui.

    v_dopts.add(drow1);
    v_dopts.add(drow2);
    v_dopts.add(drow3);
    v_d.add(d_opts);

    let d_logs_scroll = ScrollArea::new().parent(&page_d).build();
    d_logs_scroll.set_widget_resizable(true);
    d_logs_scroll.set_widget(&*d_logs.borrow());
    v_d.add(d_logs_scroll);

    // --- assemblage des onglets --------------------------------------------
    tabs.add_tab(Box::new(page_j), "Journal système");
    tabs.add_tab(Box::new(page_b), "Analyse du démarrage");
    tabs.add_tab(Box::new(page_d), "Logs Docker");
    root_l.add(tabs);

    // --- barre d'état (en bas) ---------------------------------------------
    let status_lbl = Label::new("Prêt — cliquez sur « Charger le journal ».").parent(&central).build();
    let status = status_lbl.widget_ptr() as *mut ffi::QLabel;
    root_l.add(status_lbl);

    // --- Ui -----------------------------------------------------------------
    let ui = Rc::new(Ui {
        tx,
        rx,
        j_table,
        j_rows: RefCell::new(Vec::new()),
        j_detail,
        j_count: Cell::new(std::ptr::null_mut()),
        f_scope,
        f_level,
        f_lines,
        f_filter,
        f_unit,
        f_sudo,
        f_follow,
        b_load: Cell::new(std::ptr::null_mut()),
        b_stop: Cell::new(std::ptr::null_mut()),
        follow_stop: Rc::new(RefCell::new(None)),
        follow_slot: Rc::new(RefCell::new(None)),
        boot_summary,
        boot_blame_table,
        boot_chain,
        boot_failed,
        boot_sudo,
        d_combo,
        d_containers,
        d_tail,
        d_timestamps,
        d_previous,
        d_sudo,
        d_logs,
        d_status: Cell::new(std::ptr::null_mut()),
        status,
        pw_sudo: Cell::new(pw_sudo_ptr),
    });

    // Le compteur d'entrées est créé ici (après Ui) pour être ajouté à jrow4.
    let j_count_lbl = Label::new("0 entrée(s)").build();
    ui.j_count.set(j_count_lbl.widget_ptr() as *mut ffi::QLabel);

    // --- boutons onglet journal (capturent Weak<Ui>) ------------------------
    // Pas de `.parent(&jrow4)` : jrow4 a déjà été déplacé dans v_opts ; le
    // `jrow4_h.add(...)` reparent le widget vers le jrow4 C++ (toujours vivant).
    {
        let w = Rc::downgrade(&ui);
        let btn = PushButton::new("Charger le journal")
            .default(true)
            .on_clicked(move || {
                let Some(u) = w.upgrade() else { return };
                let opts = u.current_options();
                let password = match u.sudo_password(opts.sudo) {
                    Ok(p) => p,
                    Err(msg) => {
                        u.set_status(&msg);
                        return;
                    }
                };
                u.set_status("Chargement du journal…");
                if opts.follow {
                    let (_h, stop, slot) =
                        worker::spawn_journal_follow(opts, password, u.tx.clone());
                    *u.follow_stop.borrow_mut() = Some(stop);
                    *u.follow_slot.borrow_mut() = Some(slot);
                    set_enabled(u.b_load.get(), false);
                    set_enabled(u.b_stop.get(), true);
                    u.set_status("Suivi en temps réel démarré…");
                } else {
                    worker::spawn_journal_load(opts, password, u.tx.clone());
                }
            })
            .build();
        ui.b_load.set(btn.widget_ptr());
        jrow4_h.add(btn);
    }
    {
        let w = Rc::downgrade(&ui);
        let btn = PushButton::new("Arrêter le suivi")
            .on_clicked(move || {
                let Some(u) = w.upgrade() else { return };
                let stop = u.follow_stop.borrow().clone();
                let slot = u.follow_slot.borrow().clone();
                if let (Some(stop), Some(slot)) = (stop, slot) {
                    worker::stop_follow(&stop, &slot);
                    u.set_status("Arrêt du suivi demandé…");
                }
            })
            .build();
        ui.b_stop.set(btn.widget_ptr());
        set_enabled(ui.b_stop.get(), false);
        jrow4_h.add(btn);
    }
    {
        let w = Rc::downgrade(&ui);
        let btn = PushButton::new("Lister les unités")
            .on_clicked(move || {
                let Some(u) = w.upgrade() else { return };
                let sudo = checked(u.f_sudo);
                let password = match u.sudo_password(sudo) {
                    Ok(p) => p,
                    Err(msg) => {
                        u.set_status(&msg);
                        return;
                    }
                };
                u.set_status("Récupération des unités systemd…");
                worker::spawn_units_load(sudo, password, u.tx.clone());
            })
            .build();
        jrow4_h.add(btn);
    }
    jrow4_h.add_spacer(Spacer::horizontal_expanding());
    jrow4_h.add(j_count_lbl);

    // --- bouton onglet démarrage -------------------------------------------
    {
        let w = Rc::downgrade(&ui);
        let btn = PushButton::new("Analyser le démarrage")
            .default(true)
            .on_clicked(move || {
                let Some(u) = w.upgrade() else { return };
                let sudo = checked(u.boot_sudo);
                let password = match u.sudo_password(sudo) {
                    Ok(p) => p,
                    Err(msg) => {
                        u.set_status(&msg);
                        return;
                    }
                };
                u.set_status("Analyse du démarrage en cours…");
                worker::spawn_boot_analysis(sudo, password, u.tx.clone());
            })
            .build();
        bootrow_h.add(btn);
    }

    // --- boutons onglet docker ---------------------------------------------
    {
        let w = Rc::downgrade(&ui);
        let btn = PushButton::new("Actualiser la liste")
            .on_clicked(move || {
                let Some(u) = w.upgrade() else { return };
                let sudo = checked(u.d_sudo);
                let password = match u.sudo_password(sudo) {
                    Ok(p) => p,
                    Err(msg) => {
                        u.set_status(&msg);
                        return;
                    }
                };
                u.set_status("Liste des conteneurs Docker…");
                worker::spawn_docker_list(sudo, password.or_else(|| u.header_password()), u.tx.clone());
            })
            .build();
        drow1_h.add(btn);
        drow1_h.add_spacer(Spacer::horizontal_expanding());
    }
    {
        let w = Rc::downgrade(&ui);
        let btn = PushButton::new("Charger les logs")
            .default(true)
            .on_clicked(move || {
                let Some(u) = w.upgrade() else { return };
                let label = combo(u.d_combo);
                let container = u
                    .d_containers
                    .borrow()
                    .iter()
                    .find(|c| docker_label(c) == label)
                    .map(|c| c.id.clone());
                let Some(cid) = container else {
                    u.set_status("Sélectionnez un conteneur (ou cliquez sur « Actualiser la liste »).");
                    return;
                };
                let sudo = checked(u.d_sudo);
                let password = match u.sudo_password(sudo) {
                    Ok(p) => p,
                    Err(msg) => {
                        u.set_status(&msg);
                        return;
                    }
                };
                let tail = spin(u.d_tail).clamp(10, 5000);
                let timestamps = checked(u.d_timestamps);
                let previous = checked(u.d_previous);
                u.set_status("Chargement des logs Docker…");
                set_text_edit(&u.d_logs, "");
                worker::spawn_docker_logs(cid, tail, timestamps, previous, sudo, password.or_else(|| u.header_password()), u.tx.clone());
            })
            .build();
        drow3_h.add(btn);
        let d_status_lbl = Label::new("Aucun log chargé.").build();
        ui.d_status.set(d_status_lbl.widget_ptr() as *mut ffi::QLabel);
        drow3_h.add(d_status_lbl);
    }

    // --- callback : sélection d'une ligne → détail --------------------------
    {
        let w = Rc::downgrade(&ui);
        ui.j_table.borrow_mut().connect_current_cell_changed(move || {
            if let Some(u) = w.upgrade() {
                let row = u.j_table.borrow().current_row();
                u.show_detail(row);
            }
        });
    }

    // --- conservation des layouts ------------------------------------------
    layouts.push(Box::new(root_l));
    layouts.push(Box::new(v_j));
    layouts.push(Box::new(v_opts));
    layouts.push(Box::new(jrow1_h));
    layouts.push(Box::new(jrow2_h));
    layouts.push(Box::new(jrow3_h));
    layouts.push(Box::new(jrow4_h));
    layouts.push(Box::new(v_boot));
    layouts.push(Box::new(bootrow_h));
    layouts.push(Box::new(v_blame));
    layouts.push(Box::new(v_chain));
    layouts.push(Box::new(v_failed));
    layouts.push(Box::new(v_d));
    layouts.push(Box::new(v_dopts));
    layouts.push(Box::new(drow1_h));
    layouts.push(Box::new(drow2_h));
    layouts.push(Box::new(drow3_h));

    // Le widget central est rattaché APRÈS que l'arbre soit complet.
    window.set_central_widget(&central);

    (window, ui, layouts)
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

fn main() {
    if std::env::var("QT_QPA_PLATFORM").is_err()
        && std::env::var("DISPLAY").is_err()
        && std::env::var("WAYLAND_DISPLAY").is_err()
    {
        eprintln!("ERREUR : impossible d'initialiser l'interface — aucun affichage accessible.");
        eprintln!("Lancez l'application dans une session graphique ou via xvfb-run.");
        std::process::exit(1);
    }

    let app = Application::new();
    app.set_desktop_file_name("journal-explorer");

    let (tx, rx) = channel::<UiMsg>();
    let (window, ui, layouts) = build_ui(tx, rx);

    // Pompe du canal worker → UI (QTimer 60 ms, thread principal).
    let ui_weak = Rc::downgrade(&ui);
    let pump = Timer::new(60)
        .on_timeout(move || {
            let Some(u) = ui_weak.upgrade() else { return };
            let mut n = 0;
            while let Ok(msg) = u.rx.try_recv() {
                u.handle_msg(msg);
                n += 1;
                if n > 500 {
                    break; // évite de bloquer l'UI sur un flux massif
                }
            }
        })
        .build();

    window.show();

    // Crochet de test headless : quitte après N ms (utilisé par les smoke
    // tests sous xvfb-run).
    if let Ok(ms) = std::env::var("JOURNAL_EXPLORER_SMOKE_MS") {
        if let Ok(ms) = ms.parse::<i32>() {
            Timer::single_shot(ms, || std::process::exit(0));
        }
    }

    app.exec();
    let _ = (&window, &ui, &layouts, &pump);
}