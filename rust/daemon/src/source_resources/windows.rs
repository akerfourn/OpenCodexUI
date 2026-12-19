use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::{Child, Command, Stdio};
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_CPU_RATE_CONTROL_ENABLE,
    JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_PRIORITY_CLASS, JOBOBJECT_BASIC_LIMIT_INFORMATION,
    JOBOBJECT_CPU_RATE_CONTROL_INFORMATION, JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOBOBJECTINFOCLASS, JobObjectCpuRateControlInformation,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, IDLE_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS,
};

use super::{Capabilities, Policy, Priority};
use crate::child_process::{OwnedChild, hide_window};

/// Owns the entire app-server process group for the lifetime of the relay.
pub(crate) struct Job {
    handle: OwnedHandle,
    cpu_limit_percent: Option<u32>,
}

impl Job {
    /// Keeps an installation command and its helper scripts owned without applying a resource limit.
    pub(crate) fn for_tool() -> io::Result<Self> {
        Self::new(Policy {
            priority: Priority::Normal,
            cpu_limit_percent: None,
        })
    }

    /// Creates a private group before the relay receives permission to start its app-server.
    pub(crate) fn for_policy(policy: Policy) -> io::Result<Option<Self>> {
        if policy.is_default() {
            return Ok(None);
        }
        Self::new(policy).map(Some)
    }

    /// Installs inherited priority and cleanup before adding the relay to the group.
    fn new(policy: Policy) -> io::Result<Self> {
        // A null attribute pointer makes the returned handle non-inheritable.
        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateJobObjectW returned a newly owned, valid handle.
        let job = Self {
            handle: unsafe { OwnedHandle::from_raw_handle(handle) },
            cpu_limit_percent: policy.cpu_limit_percent,
        };
        let priority = match policy.priority {
            Priority::Normal => NORMAL_PRIORITY_CLASS,
            Priority::Low => BELOW_NORMAL_PRIORITY_CLASS,
            Priority::Idle => IDLE_PRIORITY_CLASS,
        };
        let limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
            BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
                LimitFlags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_PRIORITY_CLASS,
                PriorityClass: priority,
                ..Default::default()
            },
            ..Default::default()
        };
        job.set(JobObjectExtendedLimitInformation, &limits)?;
        Ok(job)
    }

    /// Assigns the relay while its private opening pipe still holds every user-controlled process.
    pub(crate) fn assign(&self, process: &Child) -> io::Result<()> {
        // SAFETY: The job and process handles stay valid for the duration of this call.
        if unsafe { AssignProcessToJobObject(self.handle.as_raw_handle(), process.as_raw_handle()) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        if let Some(percent) = self.cpu_limit_percent {
            self.configure_cpu(percent)?;
        }
        Ok(())
    }

    /// Applies and confirms the quota after Windows has determined the parent job hierarchy.
    fn configure_cpu(&self, percent: u32) -> io::Result<()> {
        let flags = JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP;
        let quota = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION {
            ControlFlags: flags,
            Anonymous: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0 {
                CpuRate: percent * 100,
            },
        };
        self.set(JobObjectCpuRateControlInformation, &quota)?;
        let mut applied = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION::default();
        // SAFETY: The job is valid and the output buffer matches the selected Win32 information class.
        if unsafe {
            QueryInformationJobObject(
                self.handle.as_raw_handle(),
                JobObjectCpuRateControlInformation,
                ptr::from_mut(&mut applied).cast(),
                size_of_val(&applied) as u32,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: With hard-cap CPU rate control enabled, the union contains the CPU rate.
        if applied.ControlFlags != flags || unsafe { applied.Anonymous.CpuRate } != percent * 100 {
            return Err(io::Error::other(
                "Windows did not apply the requested CPU limit to the source job.",
            ));
        }
        Ok(())
    }

    /// Applies a Win32 limit structure using its exact ABI layout and size.
    fn set<T>(&self, class: JOBOBJECTINFOCLASS, value: &T) -> io::Result<()> {
        // SAFETY: The caller provides the corresponding Win32 structure for the requested class.
        if unsafe {
            SetInformationJobObject(
                self.handle.as_raw_handle(),
                class,
                ptr::from_ref(value).cast(),
                size_of::<T>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Probes the actual Job Object and assignment operations independently for priority and CPU limits.
pub(super) fn detect() -> Capabilities {
    let priority = probe(Policy {
        priority: Priority::Low,
        cpu_limit_percent: None,
    })
    .is_ok();
    let cpu_limit = probe(Policy {
        priority: Priority::Normal,
        cpu_limit_percent: Some(1),
    })
    .is_ok();
    Capabilities {
        priority,
        cpu_limit,
        cpu_limit_unavailable_reason: (!cpu_limit).then_some("windowsUnavailable"),
    }
}

/// Starts only the daemon's harmless ping mode, assigning it before allowing any input.
fn probe(policy: Policy) -> io::Result<()> {
    let job = Job::new(policy)?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    hide_window(&mut command);
    let mut child = OwnedChild(command.spawn()?);
    job.assign(&child.0)?;
    drop(child.0.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some(status) = child.0.try_wait()? {
            if status.success() {
                return Ok(());
            }
            return Err(io::Error::other("The process resource probe failed."));
        }
        thread::sleep(Duration::from_millis(15));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "The process resource probe did not exit.",
    ))
}
