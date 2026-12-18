use std::{
    collections::HashMap,
    process::{Command, Stdio},
    time::Duration,
};
use zbus::{
    blocking::{connection::Builder, Proxy},
    zvariant::Value,
};

#[derive(Clone, Copy)]
pub enum Method {
    Fingerprint,
    Desktop,
}

pub fn verify(method: Method) -> bool {
    // SAFETY: POSIX identity getters have no arguments or memory preconditions.
    let (uid, effective) = unsafe { (libc::getuid(), libc::geteuid()) };
    if uid == 0 || uid != effective {
        return false;
    }
    match method {
        Method::Fingerprint => fingerprint(),
        Method::Desktop => desktop().unwrap_or(false),
    }
}

fn local(program: &str) -> Command {
    let mut child = Command::new("/usr/bin/timeout");
    child
        .args(["-k", "1", "15", program])
        .env_clear()
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    child
}

fn fingerprint() -> bool {
    let Ok(user) = local("/usr/bin/id").arg("-un").output() else {
        return false;
    };
    if !user.status.success() {
        return false;
    }
    let Ok(name) = std::str::from_utf8(&user.stdout) else {
        return false;
    };
    // Discard enrollment data. Only the system service handles the scan.
    if !local("/usr/bin/fprintd-list")
        .arg(name.trim())
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        return false;
    }
    local("/usr/bin/fprintd-verify")
        .output()
        .is_ok_and(|result| matched(result.status.success(), &result.stdout))
}

fn matched(success: bool, output: &[u8]) -> bool {
    success
        && std::str::from_utf8(output).is_ok_and(|text| {
            text.lines().last().is_some_and(|line| {
                matches!(
                    line.trim(),
                    "Verify result: verify-match (done)" | "Verify result: verify-match"
                )
            })
        })
}

const ACTION: &str = "com.ouros.desktop.verify-owner";
type Details = HashMap<String, String>;
type Description = (
    String,
    String,
    String,
    String,
    String,
    String,
    u32,
    u32,
    u32,
    Details,
);
type Decision = (bool, bool, Details);

fn fresh_challenge((authorized, challenge, details): &Decision) -> bool {
    !authorized
        && *challenge
        && !details.contains_key("polkit.retains_authorization_after_challenge")
}

fn desktop() -> zbus::Result<bool> {
    // The system bus attests the caller. Never accept a cached grant, an admin
    // action, or a policy that would succeed without a fresh auth_self prompt.
    let bus = Builder::address("unix:path=/run/dbus/system_bus_socket")?
        .method_timeout(Duration::from_secs(30))
        .build()?;
    let Some(name) = bus.unique_name() else {
        return Ok(false);
    };
    let proxy = Proxy::new(
        &bus,
        "org.freedesktop.PolicyKit1",
        "/org/freedesktop/PolicyKit1/Authority",
        "org.freedesktop.PolicyKit1.Authority",
    )?;
    let actions: Vec<Description> = proxy.call("EnumerateActions", &("",))?;
    if !actions
        .iter()
        .any(|d| d.0 == ACTION && (d.6, d.7, d.8) == (1, 1, 1))
    {
        return Ok(false);
    }
    let subject = (
        "system-bus-name",
        HashMap::from([("name", Value::from(name.as_str()))]),
    );
    let check = |flags: u32| -> zbus::Result<Decision> {
        let (decision,): (Decision,) = proxy.call(
            "CheckAuthorization",
            &(&subject, ACTION, Details::new(), flags, ""),
        )?;
        Ok(decision)
    };
    if !fresh_challenge(&check(0)?) {
        return Ok(false);
    }
    let (authorized, challenge, details) = check(1)?;
    Ok(authorized && !challenge && !details.contains_key("polkit.temporary_authorization_id"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_terminal_match_and_success_required() {
        let yes = b"Verify result: verify-match (done)\n";
        assert!(matched(true, yes));
        assert!(!matched(false, yes));
        for line in [
            "",
            "Verify result: verify-no-match (done)",
            "verify-match",
            "Verify result: verify-match (done)\nCancelled",
        ] {
            assert!(!matched(true, line.as_bytes()));
        }
    }
    #[test]
    fn no_silent_or_remembered_grants() {
        assert!(fresh_challenge(&(false, true, Details::new())));
        assert!(!fresh_challenge(&(true, false, Details::new())));
        assert!(!fresh_challenge(&(false, false, Details::new())));
        let saved = Details::from([(
            "polkit.retains_authorization_after_challenge".into(),
            "1".into(),
        )]);
        assert!(!fresh_challenge(&(false, true, saved)));
    }
}
