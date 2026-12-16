// Intègre le logo (assets/linkmover.ico) à l'exe : c'est lui que Windows affiche dans la
// recherche, le menu Démarrer, l'Explorateur et la barre des tâches.
fn main() {
    println!("cargo:rerun-if-changed=assets/linkmover.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/linkmover.ico");
        res.set("ProductName", "LinkMover");
        res.set("FileDescription", "LinkMover");
        res.compile().expect("ressources Windows (icône) impossibles à compiler");
    }
}
