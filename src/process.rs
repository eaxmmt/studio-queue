//! Which processes run, and starting ones that end together with this one.

use std::io;
use std::process::Command;

use process_alive::State;
use process_wrap::std::{ChildWrapper, CommandWrap, KillOnDrop};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

pub(crate) fn is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    match process_alive::state(pid.into()) {
        State::Alive => true,
        State::Dead => false,
        // Either it is gone, or it belongs to somebody else. Only the slow way can tell.
        State::Unknown => is_listed(pid),
    }
}

fn is_listed(pid: u32) -> bool {
    let pid = Pid::from_u32(pid);
    let Ok(mut system) = System::new() else {
        // Better to wait for a dead one than to take Play from a live one.
        return true;
    };
    let nothing = ProcessRefreshKind::nothing();
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, nothing);
    system.process(pid).is_some()
}

/// Whether a program with this file name runs, whoever started it.
pub(crate) fn is_running(system: &mut System, exe: &str) -> bool {
    let nothing = ProcessRefreshKind::nothing();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, nothing);
    let mut all = system.processes().values();
    all.any(|process| process.name().eq_ignore_ascii_case(exe))
}

/// Starts a program without a window. All that it starts ends when this process does, even after a
/// crash.
pub(crate) fn start(command: Command) -> io::Result<Box<dyn ChildWrapper>> {
    let mut command = CommandWrap::from(command);
    command.wrap(KillOnDrop);
    #[cfg(windows)]
    {
        use process_wrap::std::{CreationFlags, JobObject};
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.wrap(CreationFlags(CREATE_NO_WINDOW));
        command.wrap(JobObject);
    }
    #[cfg(unix)]
    command.wrap(process_wrap::std::ProcessGroup::leader());
    command.spawn()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_is_alive_until_it_ends() {
        assert!(is_alive(std::process::id()));
        assert!(!is_alive(0));
        assert!(!is_alive(999_999_999));

        let program = if cfg!(windows) { "cmd.exe" } else { "cat" };
        let mut command = Command::new(program);
        // It waits for its input.
        command.stdin(std::process::Stdio::piped());
        command.stdout(std::process::Stdio::null());
        let mut child = start(command).unwrap();
        assert!(is_alive(child.id()));
        assert!(is_listed(child.id()));
        child.kill().unwrap();
        assert!(!is_listed(child.id()) || !is_alive(child.id()));
    }

    #[test]
    fn a_program_is_found_by_its_file_name() {
        let own = std::env::current_exe().unwrap();
        let own = own.file_name().unwrap().to_str().unwrap();
        let mut system = System::new().unwrap();
        assert!(is_running(&mut system, &own.to_uppercase()));
        assert!(!is_running(&mut system, "no-such.exe"));
    }
}
