<p align="center"><img src="assets/linkmover.png" width="128" alt="LinkMover"></p>

<h1 align="center">LinkMover</h1>

[English](README.md) · **Français**

[![Dernière version](https://img.shields.io/github/v/release/FurTorie/LinkMover?label=t%C3%A9l%C3%A9charger)](https://github.com/FurTorie/LinkMover/releases/latest)
[![Release](https://github.com/FurTorie/LinkMover/actions/workflows/release.yml/badge.svg)](https://github.com/FurTorie/LinkMover/actions/workflows/release.yml)
![Windows 10/11](https://img.shields.io/badge/Windows-10%20%7C%2011-0078D4)

Libère de la place sur `C:` sans rien casser. LinkMover déplace un dossier vers un autre disque et laisse une
**jonction** à sa place : Windows et tes applis trouvent toujours le dossier à son chemin habituel, alors que son
contenu est maintenant sur l'autre disque.

Fait pour le `C:` toujours plein : jeux, caches de Windows et des applis (NVIDIA, Docker, Discord…), vidéos,
téléchargements. LinkMover montre ce qui prend la place, puis l'envoie ailleurs en un clic.

![Analyser : tout le disque en arbre, trié par taille](docs/captures/analyser.png)

## Captures d'écran

| | |
| --- | --- |
| ![Clic droit : déplacer, ouvrir, supprimer](docs/captures/clic-droit.png) | ![Déplacer : copie vérifiée, puis jonction](docs/captures/deplacer.png) |
| Clic droit : déplacer, ouvrir, supprimer | Déplacer : copie vérifiée, puis jonction |

![Liaisons : tous les dossiers déplacés, par disque](docs/captures/liaisons.png)

## Télécharger

Prends **`LinkMover-Setup-X.Y.Z.exe`** dans la [dernière release](https://github.com/FurTorie/LinkMover/releases/latest)
et lance-le. Pas besoin des droits admin : LinkMover s'installe pour ton compte seulement, dans
`%LOCALAPPDATA%\Programs\LinkMover`, avec une entrée dans le menu Démarrer et un désinstalleur.

Chaque release contient aussi un `.exe` portable, si tu préfères ne rien installer.

L'installeur n'est pas signé avec un certificat payant : la première fois, Windows SmartScreen peut afficher un
avertissement. Clique sur **Informations complémentaires → Exécuter quand même**.

## Fonctions

**Analyser** : voir ce qui prend de la place

- Parcourt tout un disque ou un dossier en un seul passage, en parallèle, et l'affiche en arbre trié par taille (façon TreeSize).
- Pour chaque dossier : taille, part du dossier parent, nombre de fichiers et dernière modification ; les plus gros fichiers sont listés aussi.
- Raccourcis vers chaque disque et vers les suspects habituels (`AppData\Local`, `AppData\Roaming`, `ProgramData`…).
- Clic droit : n'afficher que ce dossier, le déplacer, l'ouvrir dans l'Explorateur, copier son chemin, **le supprimer**.

**Déplacer** : envoyer un dossier sur un autre disque

- Copie vérifiée, puis l'original est remplacé par une jonction.
- Sauvegarde avant déplacement, en option.
- Ferme les applis qui utilisent le dossier, peut arrêter un service Windows pendant l'opération.
- Mode **Forcer** : ferme tout programme qui bloque le dossier (et, en option, l'Explorateur et d'autres morceaux de Windows).
- Une copie interrompue reprend là où elle s'était arrêtée.

**Liaisons** : toutes les jonctions, par disque

- Place libérée sur chaque disque d'origine, liaisons regroupées par disque de destination.
- **Remettre** un dossier à sa place d'origine, le **redéplacer** sur un autre disque, restaurer une sauvegarde.
- Les jonctions créées hors de l'app sont importées (automatiquement au premier lancement, ou d'un bouton).

**Supprimer** : depuis l'arbre, sur n'importe quel fichier, dossier ou lien

- Vers la corbeille par défaut, ou définitivement.
- Fichiers protégés : LinkMover demande les droits admin (fenêtre UAC) seulement pour cette suppression, comme un
  `sudo`, et prend possession du contenu si Windows refuse encore.
- Pour une jonction, seul le lien est retiré, jamais ce vers quoi il pointe.

**Mises à jour**

- L'app cherche une nouvelle version au démarrage puis toutes les 6 heures. Un clic sur **Mettre à jour** télécharge
  l'installeur, vérifie son empreinte SHA-256, l'installe en silencieux et relance LinkMover.

## À savoir

- **Lance LinkMover normalement**, pas depuis une app « conteneur » (MSIX) comme Claude : les jonctions créées dans
  `AppData` y seraient invisibles pour les autres applis. LinkMover le détecte et bloque les opérations.
- Arrêter un service Windows ou toucher à `ProgramData` demande **Relancer en admin**.
- Les réglages et l'historique des liaisons sont dans `%APPDATA%\LinkMover\`.

## Compiler soi-même

Il faut Rust (stable, édition 2024) sous Windows.

```powershell
cargo build --release
```

L'exe est créé dans `target\release\linkmover.exe`. Pour construire aussi l'installeur, installe
[Inno Setup 6](https://jrsoftware.org/isinfo.php) puis lance :

```powershell
& "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe" /DAppVersion=0.1.0 installer\linkmover.iss
```

## Sortir une nouvelle version

1. Monter `version` dans `Cargo.toml`.
2. Pousser (ou fusionner) sur `main`.

Le [workflow Release](.github/workflows/release.yml) compile l'app et l'installeur, puis publie la release
`vX.Y.Z` avec l'installeur, l'exe portable et leurs fichiers `.sha256`. Les apps installées la voient toutes
seules. Seul un changement de version lance une compilation : les autres pushs (code, doc, workflow) ne démarrent
pas le workflow, ou s'arrêtent après quelques secondes de vérification si `Cargo.toml` a changé sans nouvelle
version. Pour tester l'installeur sans rien publier, lance le workflow à la main (**Actions → Release → Run
workflow**) sur une autre branche que `main`.

## Organisation du code

| Chemin | Rôle |
| --- | --- |
| `src/main.rs` | Interface et réglages |
| `src/tree.rs` | Analyse d'un disque ou d'un dossier (arbre trié par taille) |
| `src/jobs.rs` | Tâches longues : déplacer, remettre, redéplacer |
| `src/ops.rs` | Opérations disque : copie, jonctions, place libre |
| `src/procs.rs` | Détection et fermeture des programmes qui bloquent un dossier |
| `src/delete.rs` | Suppression depuis l'arbre, avec passage en admin si besoin |
| `src/update.rs` | Vérification et installation des mises à jour |
| `src/history.rs` | Historique des liaisons |
| `assets/` | Logo (`make_icon.py` régénère `linkmover.ico` et `linkmover.png`) |
| `build.rs` | Intègre le logo à l'exe |
| `installer/linkmover.iss` | Script de l'installeur Inno Setup |
| `vendor/winit` | winit corrigé (fenêtre qui grossit en boucle entre deux écrans, voir `vendor/winit/LINKMOVER.md`) |
