# Problèmes détectés — exploitation des stats

Périmètre : `~/.unharnessed/tool-usage.jsonl` (66 Mo, 43 027 lignes, 29/11→05/12),
`~/.unharnessed/logs/harness.jsonl` (+ `.old`, 27 Mo), `sessions/` (133),
`session-artifacts/` (167 dossiers), `session-leases/` (8), `ipython-jobs/` (3).

Chiffres relevés : 1 148 sessions, 26,5 h de temps outil cumulé, 2 110 échecs réels
(4,9 %), 542 échecs à l'attribution fausse, 2 625 requêtes le 05/12 (4,50 M in /
339 k out, p50 2,67 s, p99 12,3 s, max 183,6 s), 22 retries, 10 `stream_error`,
20 `kernel_error`.

## Faciles

### 1. Attribution d'erreur fausse sur les batchs `ipython` — 542/2 110 (26 %)
`crates/uh-core/src/session_engine/tool_bridge.rs:198-210`.
Chaîne de repli : `details["errorEname"]` → `None` sur un batch
(`crates/uh-core/src/tools/ipython.rs:821-824` ne pose que `status` + `cells`) →
repli sur `excerpt.lines().next()` = `[1] status=ok`.
Résultat : `error:"[1] status=ok"` alors que la vraie erreur est `[3] status=error`
dans `output`.
Correctif : 3ᵉ repli = première ligne d'excerpt contenant `status=error`, sinon
`status=<details.status>`. ~6 lignes, sémantique inchangée pour les 1 568 autres.

### 2. `tool-usage.jsonl` sans rotation — 66 Mo en 6 j (~4 Go/an)
`crates/uh-core/src/session_engine/tool_usage_log.rs:41-52`.
Correctif : au `new()`, si `metadata().len() > 64 MiB` → `rename` en
`tool-usage.jsonl.1` (écrase l'ancien `.1`). ~10 lignes.
Risque : deux process concurrents peuvent perdre au pire une ligne au rename —
acceptable pour un log de debug, à documenter.

### 3. 8 `.tmp` orphelins dans `~/.unharnessed/models/` (30/11)
`crates/uh-models/src/cache.rs:557-593`. `TempGuard` ne couvre que le process
courant ; un crash laisse le `.tmp`.
Correctif : balayage à l'ouverture du cache, `remove_file` sur les `*.tmp` de plus
d'un jour (seuil qui évite de supprimer le temp d'un writer vivant). ~12 lignes.

## Moyens

### 4. 38 `Kernel has been shut down` (20 `kernel_error` + 18 côté outil)
Le host ne redémarre pas le kernel après extinction : chaque appel suivant échoue.
Correctif propre = `ensure_kernel` avant `execute`, pas un retry.

### 5. Pas de GC des leases / `ipython-jobs`
8 dossiers de lease + 3 jobs persistants, aucune purge. TTL à écrire.

## Non traités (pas des bugs)

- 775 interruptions clavier (37 % des échecs) : comportement agent.
- Pic à 183,6 s : 1 requête sur 2 625, aucune cause dans les logs.
- Diversité provider nulle le 05/12 (100 % `ovh-proxy`, un seul modèle) : config.