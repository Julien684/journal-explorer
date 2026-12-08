//! Workers : exécution des commandes système (`journalctl`, `systemd-analyze`,
//! `systemctl`, `docker`) dans des threads dédiés, avec envoi des résultats au
//! thread principal par canal `mpsc`. Aucun widget Qt ici.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::boot::{self, BootReport};
use crate::docker::{self, Container};
use crate::journal::{self, JournalEntry, JournalOpts};

/// Messages envoyés du worker vers l'UI (thread principal).
pub enum UiMsg {
    /// chargement complet du journal terminé.
    JournalLoaded(Vec<JournalEntry>),
    /// Nouvelle entrée en mode suivi.
    JournalLine(JournalEntry),
    /// Le suivi s'est terminé (arrêt ou fin du flux).
    FollowStopped(String),
    /// Liste d'unités systemd récupérée (`journalctl -F _SYSTEMD_UNIT`).
    UnitsLoaded(Vec<String>),
    /// Analyse du démarrage terminée.
    BootLoaded(BootReport),
    /// Liste de conteneurs Docker récupérée.
    DockerContainers(Vec<Container>),
    /// Logs Docker chargés (texte brut).
    DockerLogs(String),
    /// Erreur irrécupérable affichée dans la barre d'état.
    Error(String),
}

/// Résultat d'une commande terminée.
struct CmdOut {
    stdout: String,
    stderr: String,
    code: i32,
}

/// Exécute une commande et attend sa fin (timeout inclus).
///
/// Lit stdout et stderr dans des threads dédiés *pendant* l'exécution :
/// sinon, dès que la sortie dépasse la taille du tampon de pipe (~64 Kio,
/// ce qui est le cas de `journalctl -o json -n 1000`, ~1,5 Mo), le processus
/// enfant se bloque en écriture et n'exit jamais → interblocage jusqu'au
/// timeout. Les lecteurs drainent les pipes au fur et à mesure.
fn run(cmd: &mut Command, timeout: Duration) -> Result<CmdOut, String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;

    let so_thread = child.stdout.take().map(|mut p| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = p.read_to_string(&mut s);
            s
        })
    });
    let se_thread = child.stderr.take().map(|mut p| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = p.read_to_string(&mut s);
            s
        })
    });

    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if std::time::Instant::now() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("délai dépassé".to_string());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e.to_string()),
        }
    };

    let stdout = so_thread
        .and_then(|t| t.join().ok())
        .unwrap_or_default();
    let stderr = se_thread
        .and_then(|t| t.join().ok())
        .unwrap_or_default();
    Ok(CmdOut {
        stdout,
        stderr,
        code: status.code().unwrap_or(-1),
    })
}

/// Préfixe sudo : `sudo -S -p ''` lit le mot de passe sur stdin.
fn sudo_cmd(program: &str, args: &[String], password: &str) -> Command {
    let mut cmd = Command::new("sudo");
    cmd.arg("-S").arg("-p").arg("");
    cmd.arg(program);
    cmd.args(args);
    cmd.stdin(Stdio::piped());
    let _ = password; // écrit plus bas par l'appelant
    cmd
}

/// Écrit le mot de passe sudo sur stdin d'un enfant déjà lancé.
fn feed_password(child: &mut Child, password: &str) {
    if let Some(mut si) = child.stdin.take() {
        let _ = writeln!(si, "{password}");
        let _ = si.flush();
    }
}

/// Draine stdout/stderr d'un enfant déjà lancé (en parallèle, pour éviter
/// l'interblocage de pipe sur les grosses sorties) et attend sa fin avec un
/// timeout. Renvoie la sortie complète (stdout + stderr + code).
fn reader_drain_out(child: &mut Child, timeout: Duration) -> Result<CmdOut, String> {
    let so_thread = child.stdout.take().map(|mut p| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = p.read_to_string(&mut s);
            s
        })
    });
    let se_thread = child.stderr.take().map(|mut p| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = p.read_to_string(&mut s);
            s
        })
    });

    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if std::time::Instant::now() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("délai dépassé".to_string());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e.to_string()),
        }
    };

    Ok(CmdOut {
        stdout: so_thread.and_then(|t| t.join().ok()).unwrap_or_default(),
        stderr: se_thread.and_then(|t| t.join().ok()).unwrap_or_default(),
        code: status.code().unwrap_or(-1),
    })
}

/// Variante `journalctl` : renvoie stdout ou un message d'erreur si le code de
/// sortie n'est pas 0 et que stdout est vide.
fn reader_drain(child: &mut Child, timeout: Duration) -> Result<String, String> {
    let o = reader_drain_out(child, timeout)?;
    if o.code != 0 && o.stdout.trim().is_empty() {
        return Err(if o.stderr.trim().is_empty() {
            format!("journalctl a échoué (code {})", o.code)
        } else {
            o.stderr.trim().to_string()
        });
    }
    Ok(o.stdout)
}

/// Charge le journal (mode one-shot) dans un thread dédié.
pub fn spawn_journal_load(opts: JournalOpts, password: Option<String>, tx: Sender<UiMsg>) {
    std::thread::spawn(move || {
        let args = journal::build_journalctl_args(&opts);
        let result: Result<String, String> = (|| {
            if opts.sudo {
                let pw = password.clone().unwrap_or_default();
                let mut cmd = sudo_cmd("journalctl", &args, &pw);
                cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
                let mut child = cmd.spawn().map_err(|e| e.to_string())?;
                feed_password(&mut child, &pw);
                reader_drain(&mut child, Duration::from_secs(60))
            } else {
                let mut c = Command::new("journalctl");
                c.args(&args);
                let out = run(&mut c, Duration::from_secs(60))?;
                if out.code != 0 && out.stdout.trim().is_empty() {
                    return Err(if out.stderr.trim().is_empty() {
                        format!("journalctl a échoué (code {})", out.code)
                    } else {
                        out.stderr.trim().to_string()
                    });
                }
                Ok(out.stdout)
            }
        })();
        match result {
            Ok(stdout) => {
                let mut entries = Vec::new();
                for line in stdout.lines() {
                    if let Some(e) = journal::parse_journal_line(line) {
                        entries.push(e);
                    }
                }
                let kept = journal::filter_entries(
                    entries,
                    opts.level.max_priority(),
                    &opts.free_text,
                );
                let _ = tx.send(UiMsg::JournalLoaded(kept));
            }
            Err(e) => {
                let _ = tx.send(UiMsg::Error(format!("Journal : {e}")));
            }
        }
    });
}

/// Suit le journal en temps réel (`journalctl -f`) jusqu'à l'arrêt demandé.
///
/// Retourne le handle du thread + le drapeau d'arrêt + le slot de l'enfant,
/// pour que l'UI puisse arrêter le suivi.
pub fn spawn_journal_follow(
    opts: JournalOpts,
    password: Option<String>,
    tx: Sender<UiMsg>,
) -> (
    std::thread::JoinHandle<()>,
    Arc<AtomicBool>,
    Arc<Mutex<Option<Child>>>,
) {
    let stop = Arc::new(AtomicBool::new(false));
    let child_slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
    let stop2 = Arc::clone(&stop);
    let slot2 = Arc::clone(&child_slot);

    let handle = std::thread::spawn(move || {
        let mut args = journal::build_journalctl_args(&opts);
        // En mode suivi, on borne quand même le historique initial.
        let _ = &mut args;
        let mut cmd = if opts.sudo {
            let pw = password.clone().unwrap_or_default();
            let c = sudo_cmd("journalctl", &args, &pw);
            c
        } else {
            let mut c = Command::new("journalctl");
            c.args(&args);
            c
        };
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(UiMsg::Error(format!("Suivi : {e}")));
                let _ = tx.send(UiMsg::FollowStopped("Suivi impossible.".into()));
                return;
            }
        };
        if opts.sudo {
            let pw = password.clone().unwrap_or_default();
            feed_password(&mut child, &pw);
        }
        *slot2.lock().unwrap() = Some(child);

        let stdout = slot2
            .lock()
            .unwrap()
            .as_mut()
            .and_then(|c| c.stdout.take());
        let Some(stdout) = stdout else {
            let _ = tx.send(UiMsg::Error("Suivi : flux stdout indisponible.".into()));
            let _ = tx.send(UiMsg::FollowStopped("Suivi arrêté.".into()));
            return;
        };
        let reader = BufReader::new(stdout);
        let min_p = opts.level.max_priority();
        let ft = opts.free_text.clone();
        for line in reader.lines() {
            if stop2.load(Ordering::Relaxed) {
                break;
            }
            match line {
                Ok(l) => {
                    if let Some(e) = journal::parse_journal_line(&l) {
                        if journal::passes_filter(&e, min_p, &ft) {
                            let _ = tx.send(UiMsg::JournalLine(e));
                        }
                    }
                }
                Err(_) => break,
            }
        }
        // Nettoyage : tuer l'enfant puis le récupérer.
        if let Some(mut c) = slot2.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = tx.send(UiMsg::FollowStopped("Suivi terminé.".into()));
    });

    (handle, stop, child_slot)
}

/// Arrête un suivi en cours (drapeau + kill de l'enfant).
pub fn stop_follow(stop: &Arc<AtomicBool>, slot: &Arc<Mutex<Option<Child>>>) {
    stop.store(true, Ordering::Relaxed);
    if let Some(mut c) = slot.lock().unwrap().take() {
        let _ = c.kill();
    }
}

/// Récupère la liste des unités systemd (`journalctl -F _SYSTEMD_UNIT`).
pub fn spawn_units_load(sudo: bool, password: Option<String>, tx: Sender<UiMsg>) {
    std::thread::spawn(move || {
        let args: Vec<String> = vec!["-F".into(), "_SYSTEMD_UNIT".into(), "-q".into()];
        let out = if sudo {
            let pw = password.unwrap_or_default();
            let mut cmd = sudo_cmd("journalctl", &args, &pw);
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    let _ = tx.send(UiMsg::Error(format!("Unités : {e}")));
                    return;
                }
            };
            feed_password(&mut child, &pw);
            reader_drain(&mut child, Duration::from_secs(30)).unwrap_or_default()
        } else {
            let mut cmd = Command::new("journalctl");
            cmd.args(&args);
            match run(&mut cmd, Duration::from_secs(30)) {
                Ok(o) => o.stdout,
                Err(e) => {
                    let _ = tx.send(UiMsg::Error(format!("Unités : {e}")));
                    return;
                }
            }
        };
        let mut units: Vec<String> = out
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty() && l != "_SYSTEMD_UNIT")
            .collect();
        units.sort();
        units.dedup();
        let _ = tx.send(UiMsg::UnitsLoaded(units));
    });
}

/// Analyse le démarrage : `systemd-analyze time/blame/critical-chain` +
/// `systemctl --failed`.
pub fn spawn_boot_analysis(sudo: bool, password: Option<String>, tx: Sender<UiMsg>) {
    std::thread::spawn(move || {
        let pw = password.unwrap_or_default();
        let run_tool = |tool: &str, args: &[&str]| -> String {
            if sudo {
                let a: Vec<String> = args.iter().map(|s| s.to_string()).collect();
                let mut cmd = sudo_cmd(tool, &a, &pw);
                cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
                if let Ok(mut child) = cmd.spawn() {
                    feed_password(&mut child, &pw);
                    return reader_drain(&mut child, Duration::from_secs(60)).unwrap_or_default();
                }
                String::new()
            } else {
                let mut cmd = Command::new(tool);
                cmd.args(args);
                match run(&mut cmd, Duration::from_secs(60)) {
                    Ok(o) => o.stdout,
                    Err(_) => String::new(),
                }
            }
        };

        let time_raw = run_tool("systemd-analyze", &["time"]);
        let blame_raw = run_tool("systemd-analyze", &["blame"]);
        let chain_raw = run_tool("systemd-analyze", &["critical-chain"]);
        let failed_raw = run_tool("systemctl", &["--failed", "--no-legend", "--plain"]);

        let mut report = BootReport {
            time_summary: boot::parse_time_summary(&time_raw),
            blame: boot::parse_blame(&blame_raw),
            critical_chain: chain_raw,
            failed: boot::parse_failed(&failed_raw),
            error: String::new(),
        };
        if report.time_summary.is_empty() && report.blame.is_empty() {
            report.error =
                "Aucune donnée de démarrage récupérée (systemd-analyze indisponible ?).".into();
        }
        let _ = tx.send(UiMsg::BootLoaded(report));
    });
}

// ---------------------------------------------------------------------------
// Docker : détection d'un refus d'accès et élévation automatique via sudo
// ---------------------------------------------------------------------------

/// Message affiché quand Docker exige les droits root et qu'aucun mot de passe
/// n'a été saisi dans le champ de l'en-tête.
const DOCKER_NEEDS_ROOT: &str = "Docker nécessite les droits root : saisissez le mot de passe sudo dans le champ en haut de la fenêtre, puis relancez.";

/// Vrai si la sortie d'erreur traduit un accès refusé au démon Docker.
fn docker_permission_denied(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    s.contains("permission denied")
        || s.contains("cannot connect to the docker daemon")
        || s.contains("impossible de se connecter au démon docker")
}

/// Exécute `docker <args>`, avec ou sans sudo.
fn run_docker(
    args: &[String],
    use_sudo: bool,
    password: Option<&str>,
    timeout: Duration,
) -> Result<CmdOut, String> {
    if use_sudo {
        let pw = password.unwrap_or("");
        let mut cmd = sudo_cmd("docker", args, pw);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        feed_password(&mut child, pw);
        reader_drain_out(&mut child, timeout)
    } else {
        let mut cmd = Command::new("docker");
        cmd.args(args);
        run(&mut cmd, timeout)
    }
}

/// Lance Docker et, si l'appel non privilégié est refusé pour permission,
/// réessaie AUTOMATIQUEMENT avec sudo en réutilisant le mot de passe déjà
/// saisi dans l'en-tête. L'utilisateur n'a donc pas à cocher « sudo » avant de
/// découvrir l'erreur `permission denied`.
fn docker_with_auto_sudo(
    args: &[String],
    sudo: bool,
    password: Option<String>,
    timeout: Duration,
) -> Result<CmdOut, String> {
    let pw = password.filter(|p| !p.trim().is_empty());
    let mut out = run_docker(args, sudo, pw.as_deref(), timeout)?;
    if !sudo && out.code != 0 && docker_permission_denied(&out.stderr) {
        if let Some(p) = pw.as_deref() {
            out = run_docker(args, true, Some(p), timeout)?;
        }
    }
    Ok(out)
}

/// Liste les conteneurs Docker (`docker ps -a`), avec élévation automatique.
pub fn spawn_docker_list(sudo: bool, password: Option<String>, tx: Sender<UiMsg>) {
    std::thread::spawn(move || {
        let args = docker::build_docker_ps_args();
        let pw_empty = password
            .as_deref()
            .map(|p| p.trim().is_empty())
            .unwrap_or(true);
        let out = match docker_with_auto_sudo(&args, sudo, password, Duration::from_secs(30)) {
            Ok(o) => {
                if o.code != 0 {
                    let msg = if docker_permission_denied(&o.stderr) && pw_empty {
                        DOCKER_NEEDS_ROOT.to_string()
                    } else if o.stderr.trim().is_empty() {
                        format!("Docker : code {}", o.code)
                    } else {
                        format!("Docker : {}", o.stderr.trim())
                    };
                    let _ = tx.send(UiMsg::Error(msg));
                    return;
                }
                o.stdout
            }
            Err(e) => {
                let _ = tx.send(UiMsg::Error(format!(
                    "Docker indisponible ({e}). Installez-le (paquet docker) et vérifiez qu'il est démarré."
                )));
                return;
            }
        };
        let _ = tx.send(UiMsg::DockerContainers(docker::parse_docker_ps(&out)));
    });
}

/// Charge les logs d'un conteneur (`docker logs --tail N`), avec élévation
/// automatique si le socket Docker exige les droits root.
pub fn spawn_docker_logs(
    container: String,
    tail: i32,
    timestamps: bool,
    previous: bool,
    sudo: bool,
    password: Option<String>,
    tx: Sender<UiMsg>,
) {
    std::thread::spawn(move || {
        let args = docker::build_docker_logs_args(&container, tail, timestamps, previous);
        let pw_empty = password
            .as_deref()
            .map(|p| p.trim().is_empty())
            .unwrap_or(true);
        let out = match docker_with_auto_sudo(&args, sudo, password, Duration::from_secs(60)) {
            Ok(o) => {
                if o.code != 0 && o.stdout.trim().is_empty()
                    && docker_permission_denied(&o.stderr)
                    && pw_empty
                {
                    let _ = tx.send(UiMsg::Error(DOCKER_NEEDS_ROOT.to_string()));
                    return;
                }
                let mut so = o.stdout;
                // docker logs écrit les logs du conteneur sur stdout ET stderr.
                if !o.stderr.is_empty() {
                    if !so.is_empty() {
                        so.push('\n');
                    }
                    so.push_str(&o.stderr);
                }
                if so.trim().is_empty() && o.code != 0 {
                    let _ = tx.send(UiMsg::Error(format!("Docker logs : code {}", o.code)));
                    return;
                }
                so
            }
            Err(e) => {
                let _ = tx.send(UiMsg::Error(format!("Docker logs : {e}")));
                return;
            }
        };
        let _ = tx.send(UiMsg::DockerLogs(out));
    });
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_permission_denied_recognises_socket_refusals() {
        assert!(docker_permission_denied(
            "permission denied while trying to connect to the docker API at unix:///var/run/docker.sock"
        ));
        assert!(docker_permission_denied(
            "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?"
        ));
        assert!(docker_permission_denied(
            "Got permission denied while trying to connect to the Docker daemon socket"
        ));
    }

    #[test]
    fn docker_permission_denied_ignores_other_errors() {
        assert!(!docker_permission_denied("no such container: abc"));
        assert!(!docker_permission_denied(""));
        assert!(!docker_permission_denied("Error response from daemon: Conflict"));
    }
}
