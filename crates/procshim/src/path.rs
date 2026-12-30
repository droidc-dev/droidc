//! Which files of `/proc` the shim answers for. Nothing here allocates.

/// The file bubblewrap puts in a Flatpak's root.
pub const INFO: &[u8] = b".flatpak-info";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    /// `/proc/PID/root`
    Root(u32),
    /// `/proc/PID/root/.flatpak-info`
    Info(u32),
    /// `/proc/PID/status`
    Status(u32),
    /// `/proc/1/cgroup`
    InitCgroup,
}

/// `/proc/1/cgroup` where systemd is process 1 of a host with cgroup2.
pub const INIT_CGROUP: &str = "0::/init.scope\n";

/// What an absolute path asks, `None` for nearly every one.
pub fn parse(path: &[u8]) -> Option<Asked> {
    let (pid, rest) = pid_of(path)?;
    match rest {
        b"/root" | b"/root/" => Some(Asked::Root(pid)),
        b"/status" => Some(Asked::Status(pid)),
        b"/cgroup" => (pid == 1).then_some(Asked::InitCgroup),
        _ => (rest.strip_prefix(b"/root/")? == INFO).then_some(Asked::Info(pid)),
    }
}

/// The process whose directory in `/proc` this path is. The shim opens that one for `/proc/PID/root`.
pub fn process_dir(path: &[u8]) -> Option<u32> {
    match pid_of(path)? {
        (pid, b"") => Some(pid),
        _ => None,
    }
}

fn pid_of(path: &[u8]) -> Option<(u32, &[u8])> {
    let rest = path.strip_prefix(b"/proc/")?;
    let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    let pid = std::str::from_utf8(&rest[..digits]).ok()?.parse().ok()?;
    Some((pid, &rest[digits..]))
}

/// `/proc/PID/status` with the one pid in `NSpid` twice.
pub fn two_pids(status: &str) -> String {
    let mut out = String::with_capacity(status.len() + 12);
    for line in status.split_inclusive('\n') {
        match line.strip_prefix("NSpid:").map(str::trim) {
            Some(pid) if !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) => {
                out.push_str(&format!("NSpid:\t{pid}\t{pid}\n"));
            }
            _ => out.push_str(line),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_its_paths_and_no_others() {
        assert_eq!(parse(b"/proc/12/root"), Some(Asked::Root(12)));
        assert_eq!(parse(b"/proc/12/root/"), Some(Asked::Root(12)));
        assert_eq!(parse(b"/proc/12/root/.flatpak-info"), Some(Asked::Info(12)));
        assert_eq!(parse(b"/proc/12/status"), Some(Asked::Status(12)));
        assert_eq!(parse(b"/proc/1/cgroup"), Some(Asked::InitCgroup));
        for other in [
            &b""[..],
            b"/",
            b"/proc",
            b"/proc/",
            b"/proc/self/root",
            b"/proc//root",
            b"/proc/12",
            b"/proc/12/",
            b"/proc/12/rootx",
            b"/proc/12/root/etc",
            b"/proc/12/root/.flatpak-info/x",
            b"/proc/12/statusx",
            b"/proc/12/cgroup",
            b"/proc/self/cgroup",
            b"/proc/1/cgroups",
            b"/proc/1/task/1/cgroup",
            b"/proc/12/task/12/status",
            b"/proc/99999999999/root",
            b"proc/12/root",
        ] {
            assert_eq!(parse(other), None, "{}", String::from_utf8_lossy(other));
        }
        assert_eq!(process_dir(b"/proc/12"), Some(12));
        assert_eq!(process_dir(b"/proc/12/root"), None);
        assert_eq!(process_dir(b"/proc/self"), None);
        assert_eq!(process_dir(b"/"), None);
    }

    #[test]
    fn doubles_a_single_pid() {
        assert_eq!(
            two_pids("Name:\tx\nNSpid:\t71\nNSpgid:\t71\n"),
            "Name:\tx\nNSpid:\t71\t71\nNSpgid:\t71\n"
        );
        // A real pid namespace has said it already.
        let two = "Name:\tx\nNSpid:\t71\t2\n";
        assert_eq!(two_pids(two), two);
        assert_eq!(two_pids("Name:\tx"), "Name:\tx");
    }
}
