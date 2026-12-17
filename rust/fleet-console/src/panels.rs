//! Small bridges from dashboard panels to the shell event loop.

use gpui::App;

use crate::config::{DeviceDef, GroupDef};

pub(crate) fn request_save_groups(groups: &[GroupDef], cx: &App) -> bool {
    let Some(tx) = cx.global::<crate::Shell>().tx.clone() else {
        return false;
    };
    tx.unbounded_send(crate::ShellEvent::SaveGroups(groups.to_vec())).is_ok()
}

pub(crate) fn request_save_devices(devices: &[DeviceDef], cx: &App) -> bool {
    let Some(tx) = cx.global::<crate::Shell>().tx.clone() else {
        return false;
    };
    tx.unbounded_send(crate::ShellEvent::SaveDevices(devices.to_vec())).is_ok()
}

pub(crate) fn request_generate_key(cx: &App) -> bool {
    let Some(tx) = cx.global::<crate::Shell>().tx.clone() else {
        return false;
    };
    tx.unbounded_send(crate::ShellEvent::GenerateKey).is_ok()
}

pub(crate) fn request_install_key(device_id: &str, cx: &App) -> bool {
    let Some(tx) = cx.global::<crate::Shell>().tx.clone() else {
        return false;
    };
    tx.unbounded_send(crate::ShellEvent::InstallKey(device_id.to_string())).is_ok()
}

pub(crate) fn request_deploy_helper(device_id: &str, cx: &App) -> bool {
    let Some(tx) = cx.global::<crate::Shell>().tx.clone() else {
        return false;
    };
    tx.unbounded_send(crate::ShellEvent::DeployHelper(device_id.to_string())).is_ok()
}

pub(crate) fn request_probe_now(_cx: &App) -> bool {
    PROBE_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    true
}

pub static PROBE_EPOCH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

static PUBLIC_KEY: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// The installed device public key, if one has been generated. The private
/// half is never read.
pub(crate) fn cached_public_key() -> Option<String> {
    let mut guard = PUBLIC_KEY.lock().ok()?;
    if guard.is_none() {
        let path = crate::devices::public_key_path(&crate::config::ConfigPath::detect().file());
        *guard = std::fs::read_to_string(path).ok().and_then(|text| {
            text.lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(str::to_string)
        });
    }
    guard.clone()
}

pub(crate) fn store_public_key(text: Option<String>) {
    if let Ok(mut guard) = PUBLIC_KEY.lock() {
        *guard = text;
    }
}
