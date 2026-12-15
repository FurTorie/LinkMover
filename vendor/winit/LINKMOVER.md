# winit 0.30.13, corrigé pour LinkMover

Seul changement : `src/platform_impl/windows/event_loop.rs`, traitement de `WM_DPICHANGED`
(cherche « PATCH LinkMover »).

Le problème : quand on glisse la fenêtre d'un écran à 125 % vers un écran à 100 %, winit
recalculait sa propre taille, décalait la fenêtre pour garder le curseur et la poussait vers
le nouvel écran. Pendant le glisser, elle rebasculait sans fin d'un écran à l'autre en
grossissant à chaque fois (mesuré : 1268×922 → 1983×1441 pixels, bloquée à 125 %).

La correction : appliquer tel quel le rectangle proposé par Windows, comme Microsoft le
demande (https://learn.microsoft.com/windows/win32/hidpi/wm-dpichanged).

À la prochaine mise à jour d'eframe/winit : vérifier si winit a corrigé le problème ; si oui,
supprimer ce dossier et le `[patch.crates-io]` de `Cargo.toml`.
