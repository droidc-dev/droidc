//! Diagnostics for the current process's guest environment.

use serde_json::{json, Value};
use std::io;

fn contains_ifshim(list: &str, custom: Option<&str>, comments: bool) -> bool {
    list.lines().any(|line| {
        let line = if comments {
            line.split('#').next().unwrap_or("")
        } else {
            line
        };
        line.split(|c: char| c == ':' || c.is_ascii_whitespace())
            .filter(|entry| !entry.is_empty())
            .any(|entry| {
                std::path::Path::new(entry)
                    .file_name()
                    .is_some_and(|name| name == "ifshim.so")
                    || custom.filter(|path| !path.is_empty()) == Some(entry)
            })
    })
}

fn network_shim(preload: &str, custom: Option<&str>, file: io::Result<String>) -> Value {
    let environment = contains_ifshim(preload, custom, false);
    let file = match file {
        Ok(contents) => Some(contains_ifshim(&contents, custom, true)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    };
    let (state, hint) = if environment || file == Some(true) {
        (
            "configured",
            "A preload entry is configured; check /proc/<pid>/maps to confirm it was loaded.",
        )
    } else if file.is_none() {
        (
            "unknown",
            "Cannot read /etc/ld.so.preload; check its permissions and /proc/<pid>/maps.",
        )
    } else {
        (
            "missing",
            "Network interfaces may be unavailable: configure ifshim in the guest preload or LD_PRELOAD.",
        )
    };
    json!({
        "network_shim": {
            "state": state,
            "ld_preload": environment,
            "ld_so_preload": file,
            "hint": hint,
        }
    })
}

/// Check preload configuration in this process's environment and filesystem view.
pub fn check() -> Value {
    network_shim(
        &std::env::var("LD_PRELOAD").unwrap_or_default(),
        std::env::var("DROIDC_IFSHIM").ok().as_deref(),
        std::fs::read_to_string("/etc/ld.so.preload"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_preload_sources() {
        let absent = || Err(io::Error::from(io::ErrorKind::NotFound));
        let missing = network_shim("/x/notifshim.so", None, absent());
        assert_eq!(missing["network_shim"]["state"], "missing");
        assert_eq!(missing["network_shim"]["ld_preload"], false);
        assert_eq!(missing["network_shim"]["ld_so_preload"], false);
        assert!(missing["network_shim"]["hint"]
            .as_str()
            .unwrap()
            .contains("ifshim"));

        let env = network_shim("/a.so:ifshim.so /b.so", None, absent());
        assert_eq!(env["network_shim"]["state"], "configured");
        assert_eq!(env["network_shim"]["ld_preload"], true);
        assert_eq!(env["network_shim"]["ld_so_preload"], false);
        assert_eq!(
            network_shim("/opt/ifshim.so", None, absent())["network_shim"]["state"],
            "configured"
        );

        let file = network_shim(
            "",
            None,
            Ok("# /usr/lib/droidc/ifshim.so\n/a.so\n/usr/lib/droidc/ifshim.so # shim\n".into()),
        );
        assert_eq!(file["network_shim"]["state"], "configured");
        assert_eq!(file["network_shim"]["ld_preload"], false);
        assert_eq!(file["network_shim"]["ld_so_preload"], true);
        let commented = network_shim("", None, Ok("# ifshim.so\n".into()));
        assert_eq!(commented["network_shim"]["state"], "missing");

        let custom = network_shim("/opt/network.so", Some("/opt/network.so"), absent());
        assert_eq!(custom["network_shim"]["state"], "configured");
        let disabled = network_shim("", Some(""), Ok("/other.so\n".into()));
        assert_eq!(disabled["network_shim"]["state"], "missing");

        let unknown = network_shim("", None, Err(io::ErrorKind::PermissionDenied.into()));
        assert_eq!(unknown["network_shim"]["state"], "unknown");
        assert!(unknown["network_shim"]["ld_so_preload"].is_null());
        let env_with_unreadable_file = network_shim(
            "ifshim.so",
            None,
            Err(io::ErrorKind::PermissionDenied.into()),
        );
        assert_eq!(
            env_with_unreadable_file["network_shim"]["state"],
            "configured"
        );
    }
}
