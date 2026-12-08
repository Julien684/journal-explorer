//! Logique pure d'exploration du journal système (`journalctl`).
//!
//! Toutes les fonctions de parsing / filtrage / formatage sont **pures** et
//! testables sans Qt (aucun widget créé ici), conformément aux règles de la
//! compétence `rust-qtrs-qt6-gui`.

/// Portée du journal demandée par l'utilisateur.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Tout le journal système.
    System,
    /// Uniquement les messages du noyau (`journalctl -k`).
    Kernel,
    /// Uniquement le journal de la session utilisateur (`journalctl --user`).
    User,
}

/// Filtre de niveau (sévérité syslog) appliqué aux entrées.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Tous les niveaux.
    All,
    /// Erreurs et avertissements uniquement (priorité <= 4).
    ErrWarn,
    /// Erreurs uniquement (priorité <= 3).
    ErrOnly,
}

impl Level {
    /// Priorité syslog maximale conservée, ou `None` pour « tous ».
    pub fn max_priority(self) -> Option<u32> {
        match self {
            Level::All => None,
            Level::ErrWarn => Some(4),
            Level::ErrOnly => Some(3),
        }
    }

    /// Argument `-p` à passer à `journalctl`, le cas échéant.
    pub fn journalctl_arg(self) -> Option<&'static str> {
        match self {
            Level::All => None,
            Level::ErrWarn => Some("warning"),
            Level::ErrOnly => Some("err"),
        }
    }
}

/// Options d'une requête de journal, toutes explicitement activables.
#[derive(Debug, Clone)]
pub struct JournalOpts {
    pub scope: Scope,
    pub level: Level,
    /// Nombre de lignes à récupérer (`-n`).
    pub lines: i32,
    /// Filtre libre (sous-chaîne insensible à la casse).
    pub free_text: String,
    /// Unité systemd facultative (`-u`).
    pub unit: String,
    /// Accès root via sudo.
    pub sudo: bool,
    /// Suivi temps réel (`journalctl -f`).
    pub follow: bool,
}

impl Default for JournalOpts {
    fn default() -> Self {
        Self {
            scope: Scope::System,
            level: Level::All,
            lines: 1000,
            free_text: String::new(),
            unit: String::new(),
            sudo: false,
            follow: false,
        }
    }
}

/// Une entrée du journal, normalisée depuis le JSON de `journalctl -o json`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JournalEntry {
    pub timestamp_micros: i64,
    /// Horodatage formaté en heure locale.
    pub time: String,
    pub priority: u32,
    pub priority_label: String,
    pub unit: String,
    pub identifier: String,
    pub comm: String,
    pub pid: String,
    pub exe: String,
    pub cmdline: String,
    pub uid: String,
    pub hostname: String,
    pub boot_id: String,
    pub transport: String,
    pub cgroup: String,
    pub slice: String,
    pub message: String,
    pub cursor: String,
    pub seqnum: String,
}

impl JournalEntry {
    /// Unité systemd, sinon l'identifiant syslog, sinon le nom processus.
    pub fn unit_or_ident(&self) -> String {
        if !self.unit.is_empty() {
            self.unit.clone()
        } else if !self.identifier.is_empty() {
            self.identifier.clone()
        } else if !self.comm.is_empty() {
            self.comm.clone()
        } else {
            "—".to_string()
        }
    }

    /// Texte détaillé affiché dans le panneau du bas au clic sur une ligne.
    pub fn full_detail(&self) -> String {
        let mut s = String::new();
        s.push_str(&format!("Horodatage : {}\n", self.time));
        s.push_str(&format!(
            "Priorité   : {} ({})\n",
            self.priority_label, self.priority
        ));
        s.push_str(&format!("Unité       : {}\n", or_dash(&self.unit)));
        s.push_str(&format!("Identifiant : {}\n", or_dash(&self.identifier)));
        s.push_str(&format!("Processus   : {} (PID {})\n", or_dash(&self.comm), or_dash(&self.pid)));
        s.push_str(&format!("Exécutable  : {}\n", or_dash(&self.exe)));
        s.push_str(&format!("Commande    : {}\n", or_dash(&self.cmdline)));
        s.push_str(&format!("UID         : {}\n", or_dash(&self.uid)));
        s.push_str(&format!("Hôte        : {}\n", or_dash(&self.hostname)));
        s.push_str(&format!("Boot        : {}\n", or_dash(&self.boot_id)));
        s.push_str(&format!("Transport   : {}\n", or_dash(&self.transport)));
        s.push_str(&format!("Cgroup      : {}\n", or_dash(&self.cgroup)));
        s.push_str(&format!("Slice       : {}\n", or_dash(&self.slice)));
        s.push_str(&format!("SeqNum      : {}\n", or_dash(&self.seqnum)));
        s.push_str(&format!("Curseur     : {}\n", or_dash(&self.cursor)));
        s.push_str("\nMessage :\n");
        s.push_str(&self.message);
        s
    }
}

fn or_dash(s: &str) -> &str {
    if s.is_empty() {
        "—"
    } else {
        s
    }
}

/// Libellé français d'une priorité syslog (0 = le plus sévère).
pub fn priority_label(p: u32) -> &'static str {
    match p {
        0 => "URGENCE",
        1 => "ALERTE",
        2 => "CRITIQUE",
        3 => "ERREUR",
        4 => "AVERT.",
        5 => "NOTICE",
        6 => "INFO",
        7 => "DEBUG",
        _ => "?",
    }
}

/// Formate un timestamp Unix en microsecondes en heure locale lisible.
pub fn format_time(micros: i64) -> String {
    match chrono::DateTime::from_timestamp_micros(micros) {
        Some(dt) => dt
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M:%S%.3f")
            .to_string(),
        None => format!("(micros {})", micros),
    }
}

/// Récupère une chaîne dans une valeur JSON, ou "" si absente/non-chaîne.
fn json_str(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

/// Parse une ligne de sortie `journalctl -o json` en [`JournalEntry`].
///
/// Retourne `None` si la ligne n'est pas un objet JSON valide avec un message
/// ou un horodatage exploitable (ex. lignes de bruit).
pub fn parse_journal_line(line: &str) -> Option<JournalEntry> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let obj = v.as_object()?;

    let timestamp_micros = obj
        .get("__REALTIME_TIMESTAMP")
        .and_then(|x| x.as_str())
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let priority = obj
        .get("PRIORITY")
        .and_then(|x| x.as_str())
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(6);

    let message = json_str(&v, "MESSAGE");
    let unit = json_str(&v, "_SYSTEMD_UNIT");
    let identifier = json_str(&v, "SYSLOG_IDENTIFIER");
    let comm = json_str(&v, "_COMM");

    // Une entrée utile a au moins un message, une unité ou un horodatage.
    if message.is_empty() && unit.is_empty() && identifier.is_empty() && timestamp_micros == 0 {
        return None;
    }

    Some(JournalEntry {
        timestamp_micros,
        time: format_time(timestamp_micros),
        priority,
        priority_label: priority_label(priority).to_string(),
        unit,
        identifier,
        comm,
        pid: json_str(&v, "_PID"),
        exe: json_str(&v, "_EXE"),
        cmdline: json_str(&v, "_CMDLINE"),
        uid: json_str(&v, "_UID"),
        hostname: json_str(&v, "_HOSTNAME"),
        boot_id: json_str(&v, "_BOOT_ID"),
        transport: json_str(&v, "_TRANSPORT"),
        cgroup: json_str(&v, "_SYSTEMD_CGROUP"),
        slice: json_str(&v, "_SYSTEMD_SLICE"),
        message,
        cursor: json_str(&v, "__CURSOR"),
        seqnum: json_str(&v, "__SEQNUM"),
    })
}

/// Applique le filtre de niveau + le filtre libre à une entrée.
///
/// `min_priority` : priorité syslog maximale conservée (`None` = tous).
/// `free_text` : sous-chaîne insensible à la casse recherchée dans les champs
/// texte principaux (vide = pas de filtre).
pub fn passes_filter(e: &JournalEntry, min_priority: Option<u32>, free_text: &str) -> bool {
    if let Some(maxp) = min_priority {
        if e.priority > maxp {
            return false;
        }
    }
    let ft = free_text.trim();
    if ft.is_empty() {
        return true;
    }
    let ft = ft.to_lowercase();
    e.message.to_lowercase().contains(&ft)
        || e.unit.to_lowercase().contains(&ft)
        || e.identifier.to_lowercase().contains(&ft)
        || e.comm.to_lowercase().contains(&ft)
        || e.exe.to_lowercase().contains(&ft)
        || e.cmdline.to_lowercase().contains(&ft)
}

/// Filtre une liste d'entrées selon le niveau et le texte libre.
pub fn filter_entries(
    entries: Vec<JournalEntry>,
    min_priority: Option<u32>,
    free_text: &str,
) -> Vec<JournalEntry> {
    entries
        .into_iter()
        .filter(|e| passes_filter(e, min_priority, free_text))
        .collect()
}

/// Construit les arguments `journalctl` (sans le programme ni sudo) à partir
/// des options. Fonction pure, testable.
pub fn build_journalctl_args(opts: &JournalOpts) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-q".to_string(),
        "--no-pager".to_string(),
        "-o".to_string(),
        "json".to_string(),
        "-n".to_string(),
        opts.lines.to_string(),
    ];
    match opts.scope {
        Scope::Kernel => args.push("-k".to_string()),
        Scope::User => args.push("--user".to_string()),
        Scope::System => {}
    }
    if let Some(p) = opts.level.journalctl_arg() {
        args.push("-p".to_string());
        args.push(p.to_string());
    }
    let unit = opts.unit.trim();
    if !unit.is_empty() {
        args.push("-u".to_string());
        args.push(unit.to_string());
    }
    if opts.follow {
        args.push("-f".to_string());
    }
    args
}

/// Tronque une chaîne à `max` caractères (sûr aux frontières de caractères),
/// en ajoutant « … » si tronqué.
pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_labels() {
        assert_eq!(priority_label(3), "ERREUR");
        assert_eq!(priority_label(4), "AVERT.");
        assert_eq!(priority_label(6), "INFO");
        assert_eq!(priority_label(9), "?");
    }

    #[test]
    fn level_args_and_priority() {
        assert_eq!(Level::All.journalctl_arg(), None);
        assert_eq!(Level::All.max_priority(), None);
        assert_eq!(Level::ErrWarn.journalctl_arg(), Some("warning"));
        assert_eq!(Level::ErrWarn.max_priority(), Some(4));
        assert_eq!(Level::ErrOnly.journalctl_arg(), Some("err"));
        assert_eq!(Level::ErrOnly.max_priority(), Some(3));
    }

    #[test]
    fn parse_valid_json_line() {
        let line = r#"{"__REALTIME_TIMESTAMP":"1700000000000000","PRIORITY":"6","_SYSTEMD_UNIT":"ssh.service","SYSLOG_IDENTIFIER":"sshd","_COMM":"sshd","_PID":"123","MESSAGE":"Connection from 203.0.113.5","_HOSTNAME":"test","__SEQNUM":"42"}"#;
        let e = parse_journal_line(line).expect("devrait parser");
        assert_eq!(e.priority, 6);
        assert_eq!(e.unit, "ssh.service");
        assert_eq!(e.identifier, "sshd");
        assert_eq!(e.comm, "sshd");
        assert_eq!(e.pid, "123");
        assert_eq!(e.message, "Connection from 203.0.113.5");
        assert_eq!(e.hostname, "test");
        assert_eq!(e.seqnum, "42");
        assert_eq!(e.timestamp_micros, 1700000000000000);
        assert!(!e.time.is_empty());
        assert_eq!(e.priority_label, "INFO");
    }

    #[test]
    fn parse_minimal_line() {
        let line = r#"{"MESSAGE":"hello"}"#;
        let e = parse_journal_line(line).expect("devrait parser");
        assert_eq!(e.message, "hello");
        assert_eq!(e.priority, 6); // défaut
        assert_eq!(e.timestamp_micros, 0);
    }

    #[test]
    fn parse_rejects_garbage() {
        assert!(parse_journal_line("").is_none());
        assert!(parse_journal_line("pas du json").is_none());
        assert!(parse_journal_line("{}").is_none()); // rien d'utile
        assert!(parse_journal_line("[]").is_none());
    }

    #[test]
    fn unit_or_ident_fallback() {
        let mut e = JournalEntry::default();
        assert_eq!(e.unit_or_ident(), "—");
        e.comm = "bash".into();
        assert_eq!(e.unit_or_ident(), "bash");
        e.identifier = "sudo".into();
        assert_eq!(e.unit_or_ident(), "sudo");
        e.unit = "sudo.service".into();
        assert_eq!(e.unit_or_ident(), "sudo.service");
    }

    #[test]
    fn filter_by_priority() {
        let mut e = JournalEntry::default();
        e.message = "x".into();
        e.priority = 3;
        assert!(passes_filter(&e, Some(3), ""));
        assert!(passes_filter(&e, Some(4), ""));
        assert!(!passes_filter(&e, Some(2), ""));
        assert!(passes_filter(&e, None, ""));
        e.priority = 6;
        assert!(!passes_filter(&e, Some(4), ""));
        assert!(passes_filter(&e, None, ""));
    }

    #[test]
    fn filter_by_free_text_case_insensitive() {
        let mut e = JournalEntry::default();
        e.message = "Failed to start SSH daemon".into();
        e.unit = "sshd.service".into();
        assert!(passes_filter(&e, None, "ssh"));
        assert!(passes_filter(&e, None, "FAILED"));
        assert!(passes_filter(&e, None, "sshd"));
        assert!(!passes_filter(&e, None, "apache"));
        assert!(passes_filter(&e, None, "  ")); // vide = tout
    }

    #[test]
    fn filter_combined() {
        let mut e = JournalEntry::default();
        e.message = "disk error".into();
        e.priority = 3;
        assert!(passes_filter(&e, Some(4), "disk"));
        assert!(!passes_filter(&e, Some(4), "net"));
    }

    #[test]
    fn filter_entries_list() {
        let mut a = JournalEntry::default();
        a.message = "alpha".into();
        a.priority = 3;
        let mut b = JournalEntry::default();
        b.message = "beta".into();
        b.priority = 6;
        let list = vec![a, b];
        let kept = filter_entries(list, Some(4), "");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].message, "alpha");
    }

    #[test]
    fn build_args_default() {
        let opts = JournalOpts::default();
        let args = build_journalctl_args(&opts);
        assert!(args.contains(&"-q".to_string()));
        assert!(args.contains(&"json".to_string()));
        assert!(args.contains(&"1000".to_string()));
        assert!(!args.contains(&"-k".to_string()));
        assert!(!args.contains(&"-f".to_string()));
        assert!(!args.contains(&"-p".to_string()));
    }

    #[test]
    fn build_args_kernel_follow_unit() {
        let opts = JournalOpts {
            scope: Scope::Kernel,
            level: Level::ErrOnly,
            lines: 50,
            unit: "  ssh.service ".into(),
            follow: true,
            ..Default::default()
        };
        let args = build_journalctl_args(&opts);
        assert!(args.contains(&"-k".to_string()));
        assert!(args.contains(&"-f".to_string()));
        assert!(args.contains(&"err".to_string()));
        assert!(args.contains(&"ssh.service".to_string()));
        assert!(args.contains(&"50".to_string()));
    }

    #[test]
    fn build_args_user_scope() {
        let opts = JournalOpts {
            scope: Scope::User,
            ..Default::default()
        };
        let args = build_journalctl_args(&opts);
        assert!(args.contains(&"--user".to_string()));
    }

    #[test]
    fn truncate_safe() {
        assert_eq!(truncate("abc", 5), "abc");
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("ééééé", 3), "éé…");
        assert_eq!(truncate("", 5), "");
    }

    #[test]
    fn format_time_deterministic_shape() {
        // 2023-11-14 22:13:20 UTC = 1700000000 s
        let s = format_time(1700000000_000000);
        assert!(s.contains("2023-11-14"), "obtenu : {s}");
        assert_eq!(s.len(), 23, "format attendu 'YYYY-MM-DD HH:MM:SS.mmm', obtenu : {s}");
    }

    #[test]
    fn full_detail_contains_message() {
        let mut e = JournalEntry::default();
        e.message = "tout s'est bien passé".into();
        e.unit = "test.service".into();
        let d = e.full_detail();
        assert!(d.contains("tout s'est bien passé"));
        assert!(d.contains("test.service"));
        assert!(d.contains("Message :"));
    }
}