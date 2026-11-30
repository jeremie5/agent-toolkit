use std::fs::File;
use std::io::{self, PipeReader, pipe};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, GetExitCodeProcess,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

const CLEANUP_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) struct Runner {
    job: OwnedHandle,
    process: OwnedHandle,
}

impl Runner {
    pub(super) fn spawn(
        runner: &Path,
        script: &Path,
        tree: &Path,
    ) -> io::Result<(Self, PipeReader, PipeReader)> {
        let runner = wide_path(runner)?;
        let script = wide_path(script)?;
        let directory = wide_path(tree)?;
        let mut command = Vec::new();
        for (index, path) in [runner.as_slice(), script.as_slice()]
            .into_iter()
            .enumerate()
        {
            if index != 0 {
                command.push(u16::from(b' '));
            }
            command.push(u16::from(b'"'));
            command.extend_from_slice(&path[..path.len() - 1]);
            command.push(u16::from(b'"'));
        }
        command.push(0);

        let job = new_job()?;
        let stdin = File::open(r"\\.\NUL")?;
        let (stdout, stdout_writer) = pipe()?;
        let (stderr, stderr_writer) = pipe()?;
        let stdin_handle = inheritable(&stdin)?;
        let stdout_handle = inheritable(&stdout_writer)?;
        let stderr_handle = inheritable(&stderr_writer)?;
        let std_handles = [
            stdin_handle.as_raw_handle(),
            stdout_handle.as_raw_handle(),
            stderr_handle.as_raw_handle(),
        ];
        let mut attributes = StartupAttributes::new(&std_handles)?;
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = std_handles[0];
        startup.StartupInfo.hStdOutput = std_handles[1];
        startup.StartupInfo.hStdError = std_handles[2];
        startup.lpAttributeList = attributes.as_ptr();
        let mut child = PROCESS_INFORMATION::default();
        // The primary thread stays suspended until the job owns it. The explicit handle list
        // limits inheritance to the three redirections, and the job handle stays in the parent.
        check(unsafe {
            CreateProcessW(
                runner.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_SUSPENDED | CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
                null(),
                directory.as_ptr(),
                &startup.StartupInfo,
                &mut child,
            )
        })?;
        // CreateProcessW returned two owned handles.
        let process = unsafe { OwnedHandle::from_raw_handle(child.hProcess) };
        let thread = unsafe { OwnedHandle::from_raw_handle(child.hThread) };
        if let Err(error) =
            check(unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) })
        {
            // Assignment failed, so closing the job would leave the suspended process behind.
            unsafe {
                TerminateProcess(process.as_raw_handle(), 1);
                WaitForSingleObject(process.as_raw_handle(), CLEANUP_TIMEOUT.as_millis() as u32);
            }
            return Err(error);
        }
        let owned = Self { job, process };
        if unsafe { ResumeThread(thread.as_raw_handle()) } != 1 {
            // Kill-on-close covers the whole job on every early return.
            return Err(io::Error::other(
                "could not resume the assigned runner thread",
            ));
        }
        Ok((owned, stdout, stderr))
    }

    pub(super) fn poll(&mut self) -> io::Result<Option<ExitStatus>> {
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0;
                check(unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) })?;
                self.stop()?;
                Ok(Some(ExitStatus::from_raw(code)))
            }
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub(super) fn stop(&mut self) -> io::Result<()> {
        if self.active()? == 0 {
            return Ok(());
        }
        check(unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) })?;
        let deadline = Instant::now() + CLEANUP_TIMEOUT;
        while self.active()? != 0 {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "runner job did not become empty",
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    fn active(&self) -> io::Result<u32> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        check(unsafe {
            QueryInformationJobObject(
                self.job.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                null_mut(),
            )
        })?;
        Ok(info.ActiveProcesses)
    }
}

fn check(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    // All three paths name existing objects. The two command-line arguments are files,
    // so they cannot contain double quotes or end in a path separator.
    if wide.iter().any(|c| *c == 0 || *c == u16::from(b'"')) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid Windows runner path",
        ));
    }
    wide.push(0);
    Ok(wide)
}

fn new_job() -> io::Result<OwnedHandle> {
    let handle = unsafe { CreateJobObjectW(null(), null()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let job = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    check(unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    })?;
    Ok(job)
}

fn inheritable(handle: &impl AsRawHandle) -> io::Result<OwnedHandle> {
    let process = unsafe { GetCurrentProcess() };
    let mut duplicate = null_mut();
    check(unsafe {
        DuplicateHandle(
            process,
            handle.as_raw_handle(),
            process,
            &mut duplicate,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        )
    })?;
    Ok(unsafe { OwnedHandle::from_raw_handle(duplicate) })
}

struct StartupAttributes<'a> {
    storage: Vec<usize>,
    // The handle list must outlive this attribute list and CreateProcessW.
    _handles: &'a [HANDLE; 3],
}

impl<'a> StartupAttributes<'a> {
    fn new(handles: &'a [HANDLE; 3]) -> io::Result<Self> {
        let mut bytes = 0;
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes) };
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        check(unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 1, 0, &mut bytes)
        })?;
        let mut list = Self {
            storage,
            _handles: handles,
        };
        check(unsafe {
            UpdateProcThreadAttribute(
                list.as_ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                size_of_val(handles),
                null_mut(),
                null(),
            )
        })?;
        Ok(list)
    }

    fn as_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.storage.as_mut_ptr().cast()
    }
}

impl Drop for StartupAttributes<'_> {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
    }
}
