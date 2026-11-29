//! Self re-exec on the host, where Android's linker may be the current executable.

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::Command;

pub(crate) fn command() -> io::Result<Command> {
    command_for(
        std::env::var_os("DROIDC_SELF"),
        std::env::var_os("DROIDC_LAUNCHER"),
        std::env::current_exe,
    )
}

fn command_for(
    self_path: Option<OsString>,
    launcher: Option<OsString>,
    current_exe: impl FnOnce() -> io::Result<PathBuf>,
) -> io::Result<Command> {
    Ok(match (self_path, launcher) {
        (Some(path), Some(launcher)) => {
            let mut command = Command::new(launcher);
            command.arg(path);
            command
        }
        (Some(path), None) => Command::new(path),
        (None, _) => Command::new(current_exe()?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn falls_back_to_current_exe_without_self_path() {
        for launcher in [None, Some("/system/bin/linker64".into())] {
            let command = command_for(None, launcher, || Ok("/usr/bin/droidc".into())).unwrap();
            assert_eq!(command.get_program(), "/usr/bin/droidc");
            assert_eq!(command.get_args().len(), 0);
        }
    }

    #[test]
    fn runs_self_path_directly_without_launcher() {
        let command = command_for(Some("/engine path/libdroidc.so".into()), None, || {
            panic!("current_exe should not be needed")
        })
        .unwrap();
        assert_eq!(command.get_program(), "/engine path/libdroidc.so");
        assert_eq!(command.get_args().len(), 0);
    }

    #[test]
    fn passes_self_path_to_launcher_before_command_args() {
        let mut command = command_for(
            Some("/engine path/libdroidc.so".into()),
            Some("/system/bin/linker64".into()),
            || panic!("current_exe should not be needed"),
        )
        .unwrap();
        command.args(["__enter-init", "{}", "--", "sh"]);
        assert_eq!(command.get_program(), "/system/bin/linker64");
        assert!(command.get_args().eq([
            "/engine path/libdroidc.so",
            "__enter-init",
            "{}",
            "--",
            "sh"
        ]
        .map(OsStr::new)));
    }
}
