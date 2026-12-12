#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr;

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const PROCESS_SET_QUOTA: u32 = 0x0100;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        fn GetExitCodeProcess(process: *mut c_void, exit_code: *mut u32) -> i32;
        fn CloseHandle(object: *mut c_void) -> i32;
        fn GetLastError() -> u32;
        fn CreateJobObjectW(job_attributes: *mut c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            job: *mut c_void,
            info_class: u32,
            info: *mut c_void,
            info_len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
    }

    pub fn is_pid_alive(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            let mut exit_code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut exit_code);
            CloseHandle(handle);
            ok != 0 && exit_code == STILL_ACTIVE
        }
    }

    /// Holds a Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
    /// Dropping this guard (or exiting/crashing the parent process) terminates the
    /// assigned child and its entire descendant process tree (e.g. `cmd.exe` -> `mcp.bat` -> Studio MCP).
    pub struct ChildProcessGuard {
        job: *mut c_void,
    }

    unsafe impl Send for ChildProcessGuard {}
    unsafe impl Sync for ChildProcessGuard {}

    impl ChildProcessGuard {
        pub fn new() -> Option<Self> {
            unsafe {
                let job = CreateJobObjectW(ptr::null_mut(), ptr::null());
                if job.is_null() {
                    return None;
                }
                let mut info = JobObjectExtendedLimitInformation::default();
                info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&mut info as *mut JobObjectExtendedLimitInformation).cast(),
                    size_of::<JobObjectExtendedLimitInformation>() as u32,
                );
                if ok == 0 {
                    CloseHandle(job);
                    return None;
                }
                Some(Self { job })
            }
        }

        pub fn assign_pid(&self, pid: u32) -> bool {
            if pid == 0 {
                return false;
            }
            unsafe {
                let proc = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
                if proc.is_null() {
                    return false;
                }
                let ok = AssignProcessToJobObject(self.job, proc);
                CloseHandle(proc);
                ok != 0
            }
        }
    }

    impl Drop for ChildProcessGuard {
        fn drop(&mut self) {
            if !self.job.is_null() {
                unsafe {
                    CloseHandle(self.job);
                }
                self.job = ptr::null_mut();
            }
        }
    }
}

#[cfg(unix)]
mod imp {
    const EPERM: i32 = 1;

    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }

    pub fn is_pid_alive(pid: u32) -> bool {
        if pid == 0 || pid > i32::MAX as u32 {
            return false;
        }
        let rc = unsafe { kill(pid as i32, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(EPERM)
    }

    pub struct ChildProcessGuard;

    impl ChildProcessGuard {
        pub fn new() -> Option<Self> {
            Some(Self)
        }

        pub fn assign_pid(&self, _pid: u32) -> bool {
            true
        }
    }
}

#[cfg(not(any(windows, unix)))]
mod imp {
    pub fn is_pid_alive(pid: u32) -> bool {
        pid != 0
    }

    pub struct ChildProcessGuard;

    impl ChildProcessGuard {
        pub fn new() -> Option<Self> {
            Some(Self)
        }

        pub fn assign_pid(&self, _pid: u32) -> bool {
            true
        }
    }
}

pub use imp::ChildProcessGuard;

pub fn is_pid_alive(pid: u32) -> bool {
    imp::is_pid_alive(pid)
}

#[cfg(test)]
mod tests {
    use super::{is_pid_alive, ChildProcessGuard};

    #[test]
    fn current_pid_is_alive() {
        assert!(is_pid_alive(std::process::id()));
        assert!(!is_pid_alive(0));
    }

    #[test]
    fn child_process_guard_initializes() {
        let guard = ChildProcessGuard::new();
        assert!(guard.is_some());
    }
}
