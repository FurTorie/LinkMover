# LinkMover

Petite app Windows en Rust (egui) pour libérer de la place sur `C:` : elle déplace un dossier vers un autre disque et laisse une jonction à sa place, pour que les applis continuent de le trouver.

## Fonctions

- Analyse des dossiers et de leur taille
- Déplacement avec copie vérifiée, puis création de la jonction
- Historique des liaisons, annulables
- Sauvegarde avant déplacement (option)
- Fermeture des applis qui utilisent le dossier, arrêt d'un service Windows (option)
- Import des jonctions déjà présentes

## Compiler

```powershell
cargo build --release
```

L'exe est créé dans `target\release\linkmover.exe`.

## Organisation du code

| Fichier | Rôle |
| --- | --- |
| `src/main.rs` | Interface et réglages |
| `src/jobs.rs` | Tâches longues : déplacer, annuler, restaurer |
| `src/ops.rs` | Opérations disque : copie, jonctions, suppression |
| `src/procs.rs` | Détection et fermeture des applis |
| `src/history.rs` | Historique des liaisons |

## Données

L'historique et les réglages sont dans `%APPDATA%\LinkMover\`.

## À savoir

- Lancer l'app normalement, pas depuis une app « conteneur » (MSIX) comme Claude : les jonctions créées dans AppData y seraient invisibles pour les autres applis. LinkMover le détecte et bloque les opérations.
