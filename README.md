# Journal Explorer

Explorateur graphique des journaux d'un système Linux, écrit en **Rust** avec **Qt6** (crate [`qtrs`](https://crates.io/crates/qtrs)).

![Aperçu](docs/apercu.png)

## Fonctionnalités

### Onglet « Journal système »
- Lecture du journal via `journalctl` (JSON), affichage en tableau : horodatage, niveau, unité / processus, message.
- **Portée** : tout le système, noyau (`-k`) ou journal utilisateur (`--user`).
- **Niveau** : tous, erreurs + avertissements (`-p warning`), erreurs seules (`-p err`).
- **Nombre de lignes** réglable.
- **Filtre libre** (recherche insensible à la casse sur le message / unité / processus).
- **Filtre par unité systemd** (liste peuplée par `journalctl -F _SYSTEMD_UNIT`).
- **Suivi en temps réel** (`journalctl -f`) avec bouton d'arrêt.
- **Panneau de détail** de l'entrée sélectionnée (priorité, identifiant, PID, exécutable, UID, hôte, boot ID, message complet).
- **Accès root / sudo** : mot de passe saisi dans un champ masqué en haut de la fenêtre, transmis à `sudo -S` sur l'entrée standard (jamais stocké).

### Onglet « Analyse du démarrage »
- Résumé `systemd-analyze time` (noyau + initrd + espace utilisateur).
- Unités les plus lentes (`systemd-analyze blame`).
- Chaîne critique (`systemd-analyze critical-chain`).
- Unités en échec (`systemctl --failed`).
- Option « Analyser avec sudo ».

### Onglet « Logs Docker »
- Liste des conteneurs (`docker ps -a`), nombre de lignes, horodatage, logs précédents (`--previous`), option sudo.
- Message clair si Docker est absent ou si le démon ne répond pas.

## Nouveautés

### 1.0.1
- **Docker** : élévation automatique. Si `docker` répond `permission denied` (socket
  réservé à root) et qu'un mot de passe sudo est saisi en haut de la fenêtre, la
  commande est relancée avec `sudo` — sans avoir à cocher « sudo » au préalable.
  Sans mot de passe, un message explicite indique quoi faire au lieu de l'erreur brute.

### 1.0.0
- Version initiale.

## Compilation

Prérequis : Rust stable, Qt6 (Core, Gui, Widgets, DBus) et les en-têtes de développement Qt6.

```bash
cargo build --release
# binaire : target/release/journal-explorer
```

## Installation (binaire précompilé)

```bash
curl -L -o journal-explorer https://depoa.julien68.fr/Linuxon/journal-explorer/releases/download/v1.0.1/journal-explorer-1.0.1-x86_64-linux-gnu
chmod +x journal-explorer
./journal-explorer
```

Le binaire est également attaché à la page des releases : <https://depoa.julien68.fr/Linuxon/journal-explorer/releases>.

## Lancement

```bash
./target/release/journal-explorer
```

Ou depuis un lanceur graphique : le fichier `journal-explorer.desktop` fournit une entrée de menu (catégorie Système).

Sans session graphique, un message explicite est affiché ; pour un test headless :

```bash
xvfb-run -a ./target/release/journal-explorer
```

## Notes d'architecture

- **`src/main.rs`** — interface Qt6 (qtrs) : création des widgets, onglets, pompe de messages.
- **`src/worker.rs`** — exécution des commandes système dans des threads dédiés ; les résultats remontent par un canal `mpsc` pompé par un `QTimer` (l'interface ne bloque jamais). Lecture concurrente de `stdout`/`stderr` pour éviter l'interblocage de pipe sur les grosses sorties (`journalctl -o json -n 1000` ≈ 1,5 Mo).
- **`src/journal.rs`**, **`src/boot.rs`**, **`src/docker.rs`** — construction des arguments, analyse et filtrage des sorties (couverts par des tests unitaires).

## Tests

```bash
cargo test
```

32 tests unitaires couvrent la construction des arguments `journalctl`, l'analyse des durées et sorties `systemd-analyze`, le filtrage par niveau / texte, et le parsing des sorties Docker.