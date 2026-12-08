//! Logs de conteneurs Docker : parsing de `docker ps` et construction des
//! arguments `docker logs`. Fonctions pures, testables sans Qt.

/// Un conteneur listé par `docker ps`.
#[derive(Debug, Clone, PartialEq)]
pub struct Container {
    pub id: String,
    pub names: String,
    pub image: String,
    pub status: String,
    /// « running » / « exited » / … (colonne STATE de docker ps).
    pub state: String,
}

/// Parse la sortie de
/// `docker ps -a --format '{{.ID}}\t{{.Names}}\t{{.Image}}\t{{.Status}}\t{{.State}}'`
/// (tabulation séparatrice). Les lignes vides ou mal formées sont ignorées.
pub fn parse_docker_ps(output: &str) -> Vec<Container> {
    let mut out = Vec::new();
    for line in output.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 5 {
            continue;
        }
        out.push(Container {
            id: cols[0].trim().to_string(),
            names: cols[1].trim().to_string(),
            image: cols[2].trim().to_string(),
            status: cols[3].trim().to_string(),
            state: cols[4].trim().to_string(),
        });
    }
    out
}

/// Construit les arguments `docker logs` à partir des options choisies.
///
/// `sudo` : préfixe la commande par `sudo -n` (élévation non interactive ;
/// le mot de passe est géré par l'appelant via `sudo -S` si besoin).
pub fn build_docker_logs_args(container: &str, tail: i32, timestamps: bool, previous: bool) -> Vec<String> {
    let mut args = vec!["logs".to_string(), "--tail".to_string(), tail.to_string()];
    if timestamps {
        args.push("--timestamps".to_string());
    }
    if previous {
        args.push("--previous".to_string());
    }
    args.push(container.to_string());
    args
}

/// Arguments de listage des conteneurs (toujours tous, format tabulaire).
pub fn build_docker_ps_args() -> Vec<String> {
    vec![
        "ps".to_string(),
        "-a".to_string(),
        "--format".to_string(),
        "{{.ID}}\t{{.Names}}\t{{.Image}}\t{{.Status}}\t{{.State}}".to_string(),
    ]
}

/// Libellé affiché dans la combo des conteneurs.
pub fn container_label(c: &Container) -> String {
    format!("{} — {} ({})", c.names, c.image, c.status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ps_tab_separated() {
        let out = "abc123\tweb\tnginx:latest\tUp 2 hours\trunning\ndef456\tapi\tpython:3.12\tExited (1) 5 minutes ago\texited\n";
        let cs = parse_docker_ps(out);
        assert_eq!(cs.len(), 2);
        assert_eq!(cs[0].id, "abc123");
        assert_eq!(cs[0].names, "web");
        assert_eq!(cs[0].image, "nginx:latest");
        assert_eq!(cs[0].status, "Up 2 hours");
        assert_eq!(cs[0].state, "running");
        assert_eq!(cs[1].id, "def456");
        assert_eq!(cs[1].state, "exited");
    }

    #[test]
    fn parse_ps_ignores_bad_lines() {
        let out = "\n   \nonlyonecolumn\ta\tb\n";
        let cs = parse_docker_ps(out);
        assert!(cs.is_empty());
    }

    #[test]
    fn parse_ps_empty() {
        assert!(parse_docker_ps("").is_empty());
    }

    #[test]
    fn logs_args_basic() {
        let args = build_docker_logs_args("web", 200, false, false);
        assert_eq!(args, vec!["logs", "--tail", "200", "web"]);
    }

    #[test]
    fn logs_args_full() {
        let args = build_docker_logs_args("web", 50, true, true);
        assert_eq!(
            args,
            vec!["logs", "--tail", "50", "--timestamps", "--previous", "web"]
        );
    }

    #[test]
    fn ps_args_shape() {
        let args = build_docker_ps_args();
        assert_eq!(args[0], "ps");
        assert!(args.contains(&"-a".to_string()));
        assert!(args.iter().any(|a| a.contains("{{.Names}}")));
    }

    #[test]
    fn container_label_format() {
        let c = Container {
            id: "x".into(),
            names: "web".into(),
            image: "nginx".into(),
            status: "Up 2 hours".into(),
            state: "running".into(),
        };
        assert_eq!(container_label(&c), "web — nginx (Up 2 hours)");
    }
}