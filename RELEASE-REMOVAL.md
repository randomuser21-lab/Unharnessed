# Suppression de la vérification de release et de la commande `update`

Ce fork ne contacte plus GitHub « pour lui-même » : ni au démarrage de la TUI,
ni par une commande `unharnessed update`. Le catalogue de modèles et la lookup
de version client restent intactes (hors périmètre).

## Fichiers

Supprimé :

- `crates/uh-cli/src/update.rs` — module entier : appel à
  `api.github.com/repos/unharnessed-agent/Unharnessed/releases/latest`,
  téléchargement/exécution de `install.sh` / `install.ps1`, fichier local
  `update-check.json`, comparateur de versions et son test unitaire
  `a_newer_release_is_told_and_nothing_else` (supprimé avec le module : il ne
  testait que la fonctionnalité retirée).

Modifiés :

- `crates/uh-cli/src/lib.rs` : retrait de `pub(crate) mod update;`.
- `crates/uh-cli/src/print_runtime.rs` : retrait de
  `news: crate::update::news(&options.config.agent_dir)` dans la `Start` de la
  TUI (plus de message « Update available: … » à l'ouverture).
- `crates/uh-cli/src/command_registry.rs` : retrait du `CommandSpec` `update`
  (donc plus de mention dans `--help` ni dans `help update`) ; ajout de `update`
  à `REMOVED_COMMAND_NAMES`.
- `crates/uh-cli/src/public_command.rs` : retrait de la branche de routage
  `"update" => handled_with_exit(crate::update::run(&rest))`.
- `crates/uh-tui/src/live.rs` : retrait du champ `Start::news` et du bloc qui
  l'affichait dans `Session::begin()`. `Chat::told` reste, utilisé ailleurs
  (message d'attente de sauvegarde du kernel).
- `README.md` : la phrase sur la vérification quotidienne et `unharnessed
  update` est revenue à sa formulation d'avant l'ajout de la fonctionnalité
  (« The same command updates » = ré-exécution manuelle de `install.sh`) ; le
  reste du README est inchangé.
- `RELEASE-REMOVAL.md` : cette trace.

Pourquoi `update` figure dans `REMOVED_COMMAND_NAMES` : sans cela, un premier
argument inconnu est interprété comme un message (`args::parse_args`) et
`unharnessed update` lancerait une session au lieu de renvoyer une erreur.
Ce mécanisme existant (déjà utilisé par `app`, `daemon`, `install`, `manage`,
`remove`, `uninstall`) produit `Error: Unknown command: update` (code 1), sans
aide ni flag dédié. Ce n'est pas une désactivation avec réactivation.

Non modifiés volontairement : `Cargo.toml` / `Cargo.lock` (consigne ; `reqwest`
reste donc une dépendance inutilisée de `uh-cli`, avec son commentaire
d'origine), `install.sh` / `install.ps1` et leurs E2E, le catalogue de modèles
et la lookup de version client.

## Tests ajustés

Aucun test existant n'a été modifié pour « faire passer » le changement. Aucun
test Rust E2E ne couvrait la commande `update` ou la vérification de release.
Le seul test retiré est le test unitaire contenu dans `update.rs`, supprimé avec
son module (voir ci-dessus).

- `scripts/unharnessed-client-versions-e2e.py` : hors périmètre — les
  occurrences de `update` y désignent la version de Claude Code annoncée par
  le client, pas la commande du binaire.
- `scripts/unharnessed-install-e2e.py` : hors périmètre — ses scénarios
  « update » vérifient que `install.sh` (outil invoqué par l'utilisateur)
  remplace une version installée et gère ses liens ; ils ne testent ni la
  commande `update` du binaire ni une vérification automatique.

## Vérifications

Cargo utilisé : `~/.cargo/bin/cargo`, 1.98.1 (`which cargo` ; pas
`/usr/bin/cargo`). Une seule commande cargo à la fois.

Avant la correction de consigne (commandes alors autorisées, toutes passées) :

```
$ cargo check --workspace --all-targets --locked
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 3m 52s

$ cargo clippy --workspace --all-targets --locked -- -D warnings
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 2m 04s
```

`cargo test --workspace --locked` avait été lancé puis arrêté (SIGTERM, exit
143) après la correction de consigne, avant la moindre sortie (sortie canalisée
vers `tail`) : il est remplacé par les tests ciblés ci-dessous.

Après la correction de consigne :

```
$ cargo check -p uh-cli --locked
    Checking uh-tui v0.9.8 (...)
    Checking uh-cli v0.9.8 (...)
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 2m 19s

$ cargo test -p uh-cli --lib --locked -- --nocapture
test result: ok. 108 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 30.50s

$ cargo test -p uh-tui --lib --locked -- --nocapture
test result: ok. 65 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.43s

$ cargo clippy -p uh-cli --locked -- -D warnings
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 3m 17s

$ cargo clippy -p uh-tui --locked -- -D warnings
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 53.65s

$ cargo test -p uh-cli --test acp_mode_e2e --locked
   Compiling uh-cli v0.9.8 (...)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 2m 42s
test result: ok. 21 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.56s
```

Aucun `cargo build --release` ni `--profile dist` n'a été lancé, aucun binaire
release n'a été produit. Conformément à la consigne corrigée, l'E2E utilise le
binaire debug produit par `cargo test -p uh-cli --test acp_mode_e2e`
(`env!("CARGO_BIN_EXE_unharnessed")`).

## E2E sur le vrai binaire

Binaire : `target/debug/unharnessed` (158 285 448 octets), construit par la
commande ci-dessus. `TMP` est un répertoire temporaire par exécution ;
`UNHARNESSED_OFFLINE=1` garantit qu'aucun réseau n'est sollicité.

```
$ TMP=$(mktemp -d /tmp/opencode/release-removal.XXXXXX)
$ HOME="$TMP/home" UNHARNESSED_AGENT_DIR="$TMP/agent" \
    UNHARNESSED_OFFLINE=1 ./target/debug/unharnessed update
Error: Unknown command: update
$ echo $?
1

$ HOME="$TMP/home" UNHARNESSED_AGENT_DIR="$TMP/agent" \
    UNHARNESSED_OFFLINE=1 ./target/debug/unharnessed help update
Error: Unknown command: update

$ HOME="$TMP/home" UNHARNESSED_AGENT_DIR="$TMP/agent" \
    UNHARNESSED_OFFLINE=1 ./target/debug/unharnessed update --help
Error: Unknown command: update --help

$ HOME="$TMP/home" UNHARNESSED_AGENT_DIR="$TMP/agent" \
    UNHARNESSED_OFFLINE=1 ./target/debug/unharnessed --help > "$TMP/help.txt"
$ grep -in update "$TMP/help.txt"
(no match)

$ sed -n '/^Commands:/,/^$/p' "$TMP/help.txt"
Commands:
  help     Show command help
  mcp      Manage user MCP servers
  model    Inspect available models
  session  Manage saved sessions
  prompt   Print the assembled system prompt with its layer breakdown

$ find "$TMP" -name update-check.json
(no match)
```

Donc : la commande renvoie bien une erreur « unknown command », le help ne
mentionne plus `update`, et aucun fichier `update-check.json` n'est créé.

## Recherche des références résiduelles

```
$ grep -rIn 'api.github.com/repos/unharnessed-agent\|update-check.json\|Update available\|crate::update\|mod update' --exclude-dir=.git --exclude-dir=target .
(no match)
```

Les trois occurrences restantes de `releases/latest` sont toutes liées à
l'installateur manuel, pas au binaire :

- `install.sh:200` — URL de téléchargement de l'archive avec
  `UNHARNESSED_INSTALL_FROM` ; script lancé explicitement par l'utilisateur.
- `install.ps1:171` — équivalent Windows du même téléchargement.
- `scripts/unharnessed-install-e2e.py:520` — assertion de l'E2E de
  `install.sh` sur cette URL.

Le reste des occurrences de `install.sh` / `install.ps1` concerne
l'installateur manuel (`README.md`, `.gitattributes`, workflow de release,
`scripts/unharnessed-package.sh`, E2E d'install) et l'instruction d'installation
d'uv (`crates/uh-core/src/kernel/bootstrap/venv/uv.rs`, `README.md`,
`vscode/README.md`) : aucun phone-home du binaire pour sa propre version.
