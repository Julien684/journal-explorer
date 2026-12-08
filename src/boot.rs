//! Analyse du démarrage : parsing de `systemd-analyze time` / `blame` /
//! `critical-chain`. Fonctions pures, testables sans Qt.

/// Rapport d'analyse du démarrage complet.
#[derive(Debug, Clone, Default)]
pub struct BootReport {
    /// Résumé « kernel + userspace = total » extrait, si possible.
    pub time_summary: String,
    /// Unités les plus lentes (`systemd-analyze blame`), triées par durée décroissante.
    pub blame: Vec<BlameEntry>,
    /// Chaîne critique (`systemd-analyze critical-chain`).
    pub critical_chain: String,
    /// Unités en échec (`systemctl --failed`), si disponible.
    pub failed: Vec<FailedUnit>,
    /// Message d'erreur global si une commande a échoué (non bloquant).
    pub error: String,
}

/// Une ligne de `systemd-analyze blame`.
#[derive(Debug, Clone, PartialEq)]
pub struct BlameEntry {
    pub duration_ms: u64,
    pub duration_text: String,
    pub unit: String,
}

/// Une unité en échec (`systemctl --failed`).
#[derive(Debug, Clone, PartialEq)]
pub struct FailedUnit {
    pub unit: String,
    pub load: String,
    pub state: String,
    pub description: String,
}

/// Parse une durée systemd (« 1.234s », « 772ms », « 1min 23s », « 3.5min »)
/// en millisecondes. Retourne `None` si non reconnue.
pub fn parse_duration_ms(text: &str) -> Option<u64> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    // Forme composite « 1min 23s » / « 1h 2min ».
    let mut total_ms: u64 = 0;
    let mut matched_any = false;
    let mut chars = t.chars().peekable();
    let mut num = String::new();
    while chars.peek().is_some() {
        let mut unit = String::new();
        // Nombre (avec séparateur décimal optionnel).
        let mut seen_digit = false;
        let mut seen_dot = false;
        while let Some(&c) = chars.peek() {
            if c.is_ascii_digit() {
                num.push(c);
                seen_digit = true;
                chars.next();
            } else if c == '.' && !seen_dot {
                num.push(c);
                seen_dot = true;
                chars.next();
            } else {
                break;
            }
        }
        // Unité (lettres jusqu'à l'espace).
        while let Some(&c) = chars.peek() {
            if c.is_alphabetic() {
                unit.push(c.to_ascii_lowercase());
                chars.next();
            } else {
                break;
            }
        }
        // Espace éventuel entre nombre et unité suivante.
        if chars.peek() == Some(&' ') {
            chars.next();
        }
        if !seen_digit || num.is_empty() {
            // Pas de nombre : on sort pour éviter la boucle infinie.
            if unit.is_empty() {
                break;
            }
            return None;
        }
        let value: f64 = num.parse().ok()?;
        let ms = match unit.as_str() {
            "ms" => value,
            "s" | "sec" | "secs" | "second" | "seconds" => value * 1000.0,
            "min" | "mins" | "m" => value * 60_000.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => value * 3_600_000.0,
            "us" | "µs" => value / 1000.0,
            _ => return None,
        };
        if ms > u64::MAX as f64 {
            return None;
        }
        total_ms = total_ms.saturating_add(ms as u64);
        matched_any = true;
        num.clear();
        unit.clear();
    }
    if matched_any {
        Some(total_ms)
    } else {
        None
    }
}

/// Formate des millisecondes en texte lisible (« 1,23 s », « 772 ms »,
/// « 2 min 3 s »).
pub fn format_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{:.2} s", ms as f64 / 1000.0)
    } else {
        let total_s = ms / 1000;
        let min = total_s / 60;
        let sec = total_s % 60;
        if min < 60 {
            format!("{min} min {sec} s")
        } else {
            let h = min / 60;
            let m = min % 60;
            format!("{h} h {m} min")
        }
    }
}

/// Parse la sortie de `systemd-analyze blame` en entrées triées par durée
/// décroissante. Les lignes non reconnues sont ignorées.
pub fn parse_blame(output: &str) -> Vec<BlameEntry> {
    let mut entries: Vec<BlameEntry> = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // Format : «  14.533s fstrim.service » ou « 772ms man-db.service ».
        let mut parts = line.splitn(2, char::is_whitespace);
        let (Some(dur), Some(unit)) = (parts.next(), parts.next()) else {
            continue;
        };
        let dur = dur.trim();
        let unit = unit.trim();
        if unit.is_empty() {
            continue;
        }
        if let Some(ms) = parse_duration_ms(dur) {
            entries.push(BlameEntry {
                duration_ms: ms,
                duration_text: dur.to_string(),
                unit: unit.to_string(),
            });
        }
    }
    entries.sort_by(|a, b| b.duration_ms.cmp(&a.duration_ms));
    entries
}

/// Extrait un résumé lisible de `systemd-analyze time`
/// (« Startup finished in 5.344s (kernel) + 1.867s (userspace) = 7.211s »).
pub fn parse_time_summary(output: &str) -> String {
    for line in output.lines() {
        let l = line.trim();
        if l.starts_with("Startup finished in") {
            return l.to_string();
        }
    }
    // Repli : première ligne non vide.
    output
        .lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

/// Parse la sortie de `systemctl --failed --no-legend --plain` (ou
/// `--output=json`) en unités en échec. Format table : UNIT LOAD ACTIVE SUB DESCRIPTION.
pub fn parse_failed(output: &str) -> Vec<FailedUnit> {
    let mut units = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // On découpe en 4 premiers champs ; le reste = description.
        let mut it = line.splitn(5, char::is_whitespace);
        let (Some(unit), Some(load), Some(active), Some(sub)) =
            (it.next(), it.next(), it.next(), it.next())
        else {
            continue;
        };
        let description = it.next().unwrap_or("").trim().to_string();
        units.push(FailedUnit {
            unit: unit.to_string(),
            load: load.to_string(),
            state: format!("{active} {sub}"),
            description,
        });
    }
    units
}

/// Parse la sortie JSON de `systemctl --failed --output=json` (tableau
/// d'objets avec `unit`, `load`, `active`, `sub`, `description`).
#[allow(dead_code)] // utilitaire couvert par les tests, conservé pour robustesse
pub fn parse_failed_json(output: &str) -> Vec<FailedUnit> {
    let v: serde_json::Value = match serde_json::from_str(output) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let arr = match v.as_array() {
        Some(a) => a,
        None => return Vec::new(),
    };
    arr.iter()
        .filter_map(|o| {
            let unit = o.get("unit")?.as_str()?.to_string();
            let load = o.get("load").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let active = o.get("active").and_then(|x| x.as_str()).unwrap_or("");
            let sub = o.get("sub").and_then(|x| x.as_str()).unwrap_or("");
            let description = o
                .get("description")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            Some(FailedUnit {
                unit,
                load,
                state: format!("{active} {sub}"),
                description,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_durations() {
        assert_eq!(parse_duration_ms("772ms"), Some(772));
        assert_eq!(parse_duration_ms("14.533s"), Some(14533));
        assert_eq!(parse_duration_ms("5.344s"), Some(5344));
        assert_eq!(parse_duration_ms("1min 23s"), Some(83000));
        assert_eq!(parse_duration_ms("3.5min"), Some(210000));
        assert_eq!(parse_duration_ms("1h"), Some(3600000));
        assert_eq!(parse_duration_ms("2h 5min"), Some(7500000));
        assert_eq!(parse_duration_ms("0s"), Some(0));
    }

    #[test]
    fn parse_durations_invalid() {
        assert_eq!(parse_duration_ms(""), None);
        assert_eq!(parse_duration_ms("abc"), None);
        assert_eq!(parse_duration_ms("12parsecs"), None);
        assert_eq!(parse_duration_ms("s"), None);
    }

    #[test]
    fn format_durations() {
        assert_eq!(format_duration_ms(772), "772 ms");
        assert_eq!(format_duration_ms(14533), "14.53 s");
        assert_eq!(format_duration_ms(83000), "1 min 23 s");
        assert_eq!(format_duration_ms(3600000), "1 h 0 min");
    }

    #[test]
    fn parse_blame_sorted() {
        let out = "  14.533s fstrim.service\n  772ms man-db.service\n  377ms apt-daily.service\n";
        let entries = parse_blame(out);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].unit, "fstrim.service");
        assert_eq!(entries[0].duration_ms, 14533);
        assert_eq!(entries[1].unit, "man-db.service");
        assert_eq!(entries[2].unit, "apt-daily.service");
    }

    #[test]
    fn parse_blame_ignores_junk() {
        let out = "garbage line without unit\n\n  1.5s good.service\n";
        let entries = parse_blame(out);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].unit, "good.service");
    }

    #[test]
    fn parse_time_summary_extraction() {
        let out = "Startup finished in 5.344s (kernel) + 1.867s (userspace) = 7.211s\ngraphical.target reached after 1.764s in userspace.\n";
        let s = parse_time_summary(out);
        assert_eq!(s, "Startup finished in 5.344s (kernel) + 1.867s (userspace) = 7.211s");
    }

    #[test]
    fn parse_time_summary_fallback() {
        let s = parse_time_summary("only line here");
        assert_eq!(s, "only line here");
        assert_eq!(parse_time_summary(""), "");
    }

    #[test]
    fn parse_failed_table() {
        let out = "  failed.service loaded failed failed Ma description\n  other.service not-found inactive dead\n";
        let units = parse_failed(out);
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].unit, "failed.service");
        assert_eq!(units[0].load, "loaded");
        assert_eq!(units[0].state, "failed failed");
        assert_eq!(units[0].description, "Ma description");
        assert_eq!(units[1].unit, "other.service");
    }

    #[test]
    fn parse_failed_json_util() {
        let out = r#"[{"unit":"a.service","load":"loaded","active":"failed","sub":"failed","description":"Desc A"},{"unit":"b.service","load":"not-found","active":"inactive","sub":"dead","description":""}]"#;
        let units = parse_failed_json(out);
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].unit, "a.service");
        assert_eq!(units[0].description, "Desc A");
        assert_eq!(units[1].unit, "b.service");
        assert!(parse_failed_json("pas du json").is_empty());
        assert!(parse_failed_json("{}").is_empty());
    }
}