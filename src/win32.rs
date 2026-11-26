// language: Rust, file: src/win32.rs, target: Windows 11
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::time::Duration;

pub type HANDLE = *mut c_void;
pub type BOOL = i32;
pub type DWORD = u32;
#[allow(non_camel_case_types)]
pub type ULONG_PTR = usize;

pub const FALSE: BOOL = 0;
#[allow(dead_code)]
pub const TRUE: BOOL = 1;

pub const WAIT_OBJECT_0: DWORD = 0x00000000;
pub const WAIT_TIMEOUT: DWORD = 0x00000102;
pub const WAIT_ABANDONED: DWORD = 0x00000080;
#[allow(dead_code)]
pub const INFINITE: DWORD = 0xFFFFFFFF;

pub const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: DWORD = 0x00002000;
#[allow(dead_code)]
pub const JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK: DWORD = 0x00001000;
pub const JOB_OBJECT_LIMIT_JOB_MEMORY: DWORD = 0x00000200;
#[allow(dead_code)]
pub const JOB_OBJECT_LIMIT_PROCESS_MEMORY: DWORD = 0x00000100;

#[allow(non_upper_case_globals)]
pub const JobObjectExtendedLimitInformation: DWORD = 9;

#[repr(C)]
#[derive(Default)]
pub struct IO_COUNTERS {
    pub read_operation_count: u64,
    pub write_operation_count: u64,
    pub other_operation_count: u64,
    pub read_transfer_count: u64,
    pub write_transfer_count: u64,
    pub other_transfer_count: u64,
}

#[repr(C)]
#[derive(Default)]
pub struct JOBOBJECT_BASIC_LIMIT_INFORMATION {
    pub per_process_user_time_limit: i64,
    pub per_job_user_time_limit: i64,
    pub limit_flags: DWORD,
    pub minimum_working_set_size: usize,
    pub maximum_working_set_size: usize,
    pub active_process_limit: DWORD,
    pub affinity: ULONG_PTR,
    pub priority_class: DWORD,
    pub scheduling_class: DWORD,
}

#[repr(C)]
#[derive(Default)]
pub struct JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
    pub basic_limit_information: JOBOBJECT_BASIC_LIMIT_INFORMATION,
    pub io_info: IO_COUNTERS,
    pub process_memory_limit: usize,
    pub job_memory_limit: usize,
    pub peak_process_memory_used: usize,
    pub peak_job_memory_used: usize,
}

#[link(name = "kernel32")]
extern "system" {
    pub fn CreateMutexW(
        lpMutexAttributes: *mut c_void,
        bInitialOwner: BOOL,
        lpName: *const u16,
    ) -> HANDLE;
    pub fn ReleaseMutex(hMutex: HANDLE) -> BOOL;
    pub fn WaitForSingleObject(hHandle: HANDLE, dwMilliseconds: DWORD) -> DWORD;
    pub fn CloseHandle(hObject: HANDLE) -> BOOL;

    #[allow(dead_code)]
    pub fn CreateEventW(
        lpEventAttributes: *mut c_void,
        bManualReset: BOOL,
        bInitialState: BOOL,
        lpName: *const u16,
    ) -> HANDLE;
    #[allow(dead_code)]
    pub fn SetEvent(hEvent: HANDLE) -> BOOL;
    #[allow(dead_code)]
    pub fn ResetEvent(hEvent: HANDLE) -> BOOL;

    pub fn CreateJobObjectW(lpJobAttributes: *mut c_void, lpName: *const u16) -> HANDLE;
    pub fn SetInformationJobObject(
        hJob: HANDLE,
        JobObjectInformationClass: DWORD,
        lpJobObjectInformation: *const c_void,
        cbJobObjectInformationLength: DWORD,
    ) -> BOOL;
    pub fn AssignProcessToJobObject(hJob: HANDLE, hProcess: HANDLE) -> BOOL;
    pub fn TerminateJobObject(hJob: HANDLE, uExitCode: u32) -> BOOL;
}

pub fn to_wide_chars(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub fn decode_ntstatus(code: u32) -> Option<(&'static str, &'static str)> {
    match code {
        0xC0000005 => Some((
            "STATUS_ACCESS_VIOLATION",
            "Segmentation fault / invalid memory dereference",
        )),
        0xC00000FD => Some((
            "STATUS_STACK_OVERFLOW",
            "Recursive stack allocation exceeded limit",
        )),
        0x80000003 => Some((
            "STATUS_BREAKPOINT",
            "Assertion failed or __debugbreak() hit",
        )),
        0xC0000409 => Some((
            "STATUS_STACK_BUFFER_OVERRUN",
            "Security check failure (__fastfail / stack canary)",
        )),
        0xC0000017 => Some(("STATUS_NO_MEMORY", "Virtual memory allocation exhausted")),
        0xC0000374 => Some((
            "STATUS_HEAP_CORRUPTION",
            "Heap corruption or use-after-free detected",
        )),
        0xC0000008 => Some(("STATUS_INVALID_HANDLE", "Invalid Win32 handle referenced")),
        0xC0000142 => Some((
            "STATUS_DLL_INIT_FAILED",
            "DLL initialization routine failed",
        )),
        0xC000001D => Some((
            "STATUS_ILLEGAL_INSTRUCTION",
            "CPU executed an invalid or unsupported instruction",
        )),
        0xC0000094 => Some(("STATUS_INTEGER_DIVIDE_BY_ZERO", "Integer divide by zero")),
        0xC0000025 => Some((
            "STATUS_NONCONTINUABLE_EXCEPTION",
            "Process attempted to continue an unhandled exception",
        )),
        _ => None,
    }
}

pub struct KernelMutex {
    handle: HANDLE,
    owned: bool,
}

impl KernelMutex {
    pub fn acquire(name: &str, timeout: Duration) -> Result<Self, String> {
        let wide = to_wide_chars(name);
        let handle = unsafe { CreateMutexW(std::ptr::null_mut(), FALSE, wide.as_ptr()) };
        if handle.is_null() {
            return Err("CreateMutexW returned null".to_string());
        }

        let ms = timeout.as_millis() as DWORD;
        let res = unsafe { WaitForSingleObject(handle, ms) };
        if res == WAIT_OBJECT_0 || res == WAIT_ABANDONED {
            Ok(Self {
                handle,
                owned: true,
            })
        } else if res == WAIT_TIMEOUT {
            unsafe { CloseHandle(handle) };
            Err(format!(
                "Timed out acquiring mutex '{}' after {:?}",
                name, timeout
            ))
        } else {
            unsafe { CloseHandle(handle) };
            Err(format!(
                "WaitForSingleObject failed on mutex '{}' with code {}",
                name, res
            ))
        }
    }
}

impl Drop for KernelMutex {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            if self.owned {
                unsafe {
                    ReleaseMutex(self.handle);
                }
                self.owned = false;
            }
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

#[allow(dead_code)]
pub struct DoorbellEvent {
    handle: HANDLE,
}

#[allow(dead_code)]
impl DoorbellEvent {
    pub fn open_or_create(name: &str) -> Result<Self, String> {
        let wide = to_wide_chars(name);
        let handle = unsafe { CreateEventW(std::ptr::null_mut(), FALSE, FALSE, wide.as_ptr()) };
        if handle.is_null() {
            Err("CreateEventW returned null".to_string())
        } else {
            Ok(Self { handle })
        }
    }

    pub fn ring(&self) {
        if !self.handle.is_null() {
            unsafe { SetEvent(self.handle) };
        }
    }

    pub fn wait(&self, timeout: Duration) -> bool {
        if self.handle.is_null() {
            return false;
        }
        let ms = timeout.as_millis() as DWORD;
        let res = unsafe { WaitForSingleObject(self.handle, ms) };
        res == WAIT_OBJECT_0
    }
}

impl Drop for DoorbellEvent {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { CloseHandle(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

pub struct JobSandbox {
    handle: HANDLE,
}

impl JobSandbox {
    pub fn new(memory_limit_mb: usize) -> Result<Self, String> {
        let handle = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
        if handle.is_null() {
            return Err("CreateJobObjectW returned null".to_string());
        }

        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.basic_limit_information.limit_flags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_JOB_MEMORY;
        info.job_memory_limit = memory_limit_mb * 1024 * 1024;

        let ret = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as DWORD,
            )
        };

        if ret == 0 {
            unsafe { CloseHandle(handle) };
            return Err("SetInformationJobObject failed".to_string());
        }

        Ok(Self { handle })
    }

    /// Places `child` in the job. Borrowing the `Child` keeps its process
    /// handle open for the call, which is what makes this safe.
    pub fn assign_child(&self, child: &std::process::Child) -> Result<(), String> {
        use std::os::windows::io::AsRawHandle;
        let ret = unsafe { AssignProcessToJobObject(self.handle, child.as_raw_handle() as HANDLE) };
        if ret == 0 {
            Err("AssignProcessToJobObject failed".to_string())
        } else {
            Ok(())
        }
    }

    pub fn terminate(&self, exit_code: u32) {
        if !self.handle.is_null() {
            unsafe { TerminateJobObject(self.handle, exit_code) };
        }
    }
}

impl Drop for JobSandbox {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { CloseHandle(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_mutex_excludes_other_threads_until_dropped() {
        let name = format!("Local\\swarm-test-mutex-{}", std::process::id());
        let held = KernelMutex::acquire(&name, Duration::from_secs(5)).expect("first acquire");

        let contender = name.clone();
        let blocked = std::thread::spawn(move || {
            KernelMutex::acquire(&contender, Duration::from_millis(200)).is_err()
        })
        .join()
        .unwrap();
        assert!(
            blocked,
            "a second thread must time out while the mutex is held"
        );

        drop(held);
        let contender = name.clone();
        let acquired = std::thread::spawn(move || {
            KernelMutex::acquire(&contender, Duration::from_secs(5)).is_ok()
        })
        .join()
        .unwrap();
        assert!(acquired);
    }

    #[test]
    fn ntstatus_codes_decode_to_symbols() {
        assert_eq!(
            decode_ntstatus(0xC0000005).map(|d| d.0),
            Some("STATUS_ACCESS_VIOLATION")
        );
        assert_eq!(
            decode_ntstatus(0xC0000409).map(|d| d.0),
            Some("STATUS_STACK_BUFFER_OVERRUN")
        );
        assert!(decode_ntstatus(1).is_none());
    }
}
