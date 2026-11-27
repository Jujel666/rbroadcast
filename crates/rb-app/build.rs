//! Вбудовує в rbroadcast.exe значок і інформацію про версію (видно у Провіднику та «Програмах»).
fn main() {
    println!("cargo:rerun-if-changed=../../assets/rbroadcast.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/rbroadcast.ico");
        res.set("ProductName", "rbroadcast");
        res.set("FileDescription", "rbroadcast — noise removal and camera effects");
        res.set("CompanyName", "Jujel666");
        res.set("LegalCopyright", "MIT OR Apache-2.0");
        if let Err(e) = res.compile() {
            // Без значка програма все одно працює — не валимо збірку.
            println!("cargo:warning=не вдалося вбудувати значок: {e}");
        }
    }
}
