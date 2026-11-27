//! Автозапуск з Windows: HKCU\Software\Microsoft\Windows\CurrentVersion\Run.
//! Запускаємось з `--minimized`, щоб одразу сховатися в трей.

use anyhow::Result;
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};
use winreg::RegKey;

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const NAME: &str = "rbroadcast";

fn command() -> Result<String> {
    Ok(format!("\"{}\" --minimized", std::env::current_exe()?.display()))
}

pub fn is_enabled() -> bool {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(RUN, KEY_READ)
        .and_then(|k| k.get_value::<String, _>(NAME))
        .is_ok()
}

pub fn set(enabled: bool) -> Result<()> {
    let key = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN, KEY_READ | KEY_WRITE)?;
    if enabled {
        key.set_value(NAME, &command()?)?;
    } else if key.get_value::<String, _>(NAME).is_ok() {
        key.delete_value(NAME)?;
    }
    Ok(())
}
