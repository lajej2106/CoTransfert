# cotransfert-hub (portage Rust du cote hub)

Portage **du seul cote hub (serveur)** de CoTransfert en Rust, pour Linux.
Compatible sur le fil avec le **client Java** (meme protocole de cadres, meme
CRC-32C) : le client peut etre sous Linux ou Windows. **Pas d'IHM web.**

Le hub ecoute ; le client compose la connexion (une seule connexion TCP
persistante full-duplex, lien direct en clair).

## Construire et tester

```bash
cargo build --release
cargo test
```

Aucune dependance externe (std uniquement).

## Lancer

```bash
cotransfert-hub <dossier-a-synchroniser> [--slave] \
    [--policy keep-both|master-wins|newer-wins] [--port <n>]
```

- Le hub est **maitre** par defaut (`--slave` pour l'inverse).
- Politique de conflit par defaut : `keep-both`.
- `--port` permet de tourner a cote du hub Java (port 47777) pendant la bascule.

## Ce qui est porte

- Codec de cadres compatible bit pour bit (`frame.rs`).
- CRC-32C identique au JDK (`index.rs`) + index de reference persiste en TSV.
- Scan initial, echange des manifestes, **reconciliation** (dernier modifie
  gagne, suppressions hors-ligne).
- Boucle recepteur ; application des fichiers et suppressions entrants.
- **Conflits** : `keep-both` (copie `.conflict-peer-<horodatage>`),
  `master-wins`, `newer-wins`. Ecriture atomique (tmp puis renommage).
- Resolution de chemin durcie (`relpath.rs`) : aucune sortie de la racine.

## Ce qui n'est PAS (encore) porte

- `Watcher` live + anti-echo (suppressUpsert/suppressDelete).
- `.syncignore` synchronise et sa logique de modele. Ici `.cotransfert` est
  exclu en entier : `.syncignore` n'est ni synchronise ni honore.
- Resolution interactive des conflits (emission d'`OP_RESOLVED`/`OP_RESOLVED_ACK`,
  pilotee par l'IHM web, hors perimetre). Les cadres recus sont draines sans effet.
- Fichiers en attente sur cible verrouillee (Pending/TargetBusy), remontee
  d'etat `OP_STATUS`, changements hors session, session chiffree (AES-GCM),
  beacon de decouverte, tampons socket 8 Mio.
