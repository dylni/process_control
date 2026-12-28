use std::assert_matches;
use std::ffi::CString;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::fs::OpenOptions;
use std::io;
use std::io::Write;
pub(super) use std::os::fd::OwnedFd;
use std::os::raw::c_int;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::process::Child;
use std::time::Duration;

#[cfg(all(target_env = "gnu", target_os = "linux"))]
use libc::__rlimit_resource_t;

use super::ProcessOptions;
use super::TerminationBehavior;
use super::WaitResult;

macro_rules! if_waitid {
    ( $($item:item)+ ) => {
    $(
        #[::attr_alias::eval]
        #[attr_alias(unix_waitid)]
        $item
    )+
    };
}

mod exit_status;
pub(super) use exit_status::ExitStatus;

mod read;
pub(super) use read::read2;

mod wait;

macro_rules! if_memory_limit {
    ( $($item:item)+ ) => {
    $(
        #[::attr_alias::eval]
        #[attr_alias(memory_limit)]
        $item
    )+
    };
}

if_memory_limit! {
    use std::ptr;

    use libc::rlimit;
    use libc::RLIMIT_AS;
}

macro_rules! if_raw_pid {
    ( $($item:item)+ ) => {
    $(
        #[::attr_alias::eval]
        #[attr_alias(raw_pid)]
        $item
    )+
    };
}

if_raw_pid! {
    use libc::pid_t;
}

if_waitid! {
    use libc::id_t;
}

#[cfg(any(
    all(target_env = "musl", target_os = "linux"),
    target_os = "android",
))]
type LimitResource = c_int;
#[cfg(all(target_env = "gnu", target_os = "linux"))]
type LimitResource = __rlimit_resource_t;

fn check_syscall(result: c_int) -> io::Result<()> {
    if result >= 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[attr_alias::eval]
#[attr_alias(raw_pid)]
#[derive(Debug)]
struct RawPid(pid_t);

#[attr_alias::eval]
#[attr_alias(raw_pid)]
impl RawPid {
    fn new(process: &Child) -> Self {
        let pid: u32 = process.id();
        Self(pid.try_into().expect("process identifier is invalid"))
    }

    #[attr_alias(unix_waitid)]
    const fn as_id(&self) -> id_t {
        static_assert!(pid_t::MAX == i32::MAX);
        static_assert!(size_of::<pid_t>() <= size_of::<id_t>());

        self.0 as _
    }
}

#[derive(Debug)]
struct ControlGroup {
    dir: PathBuf,
    delete_on_drop: bool,
}

impl ControlGroup {
    fn root() -> io::Result<Self> {
        let mut dir = OsStr::new("/sys/fs/cgroup/").to_os_string();

        dir.push(OsStr::from_bytes(
            fs::read("/proc/self/cgroup")?
                .split(|&x| x == b'\n')
                .find_map(|x| x.strip_prefix(b"0::/"))
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::Unsupported,
                        "cgroup v2 not available",
                    )
                })?,
        ));

        Ok(Self {
            dir: dir.into(),
            delete_on_drop: false,
        })
    }

    fn create(&self) -> io::Result<Self> {
        let dir = self.dir.join("process_control-XXXXXX");
        let mut dir = CString::new(dir.as_os_str().as_bytes())?.into_raw();

        dir = unsafe { libc::mkdtemp(dir) };
        if dir.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self {
                dir: OsString::from_vec(unsafe {
                    CString::from_raw(dir).into_bytes()
                })
                .into(),
                delete_on_drop: true,
            })
        }
    }

    fn config(&self, name: &str, value: &str) -> io::Result<()> {
        OpenOptions::new()
            .write(true)
            .open(self.dir.join(name))?
            .write_all(value.as_bytes())
    }
}

impl Drop for ControlGroup {
    fn drop(&mut self) {
        if self.delete_on_drop {
            // The process may not have exited, even if terminated. This is
            // also a best-effort attempt, which is why errors are ignored.
            let _ = fs::remove_dir(&self.dir);
        }
    }
}

#[attr_alias::eval]
#[derive(Debug)]
pub(super) struct Process<'a> {
    inner: &'a mut Child,
    #[attr_alias(raw_pid)]
    pid: RawPid,
    cgroup: Option<ControlGroup>,
    terminate_on_drop: bool,
}

#[attr_alias::eval]
impl<'a> Process<'a> {
    pub(super) fn new(process: &'a mut Child) -> Self {
        Self {
            #[attr_alias(raw_pid)]
            pid: RawPid::new(process),
            inner: process,
            cgroup: None,
            terminate_on_drop: false,
        }
    }

    #[attr_alias(memory_limit)]
    fn set_limit(
        &mut self,
        resource: LimitResource,
        limit: usize,
    ) -> io::Result<()> {
        cfg_select! {
            target_pointer_width = "32" => {
                type PointerWidth = u32;
            }
            target_pointer_width = "64" => {
                type PointerWidth = u64;
            }
            _ => {
                compile_error!("unsupported pointer width");
            }
        }

        let limit = PointerWidth::try_from(limit)
            .expect("`usize` too large for pointer width")
            .into();

        check_syscall(unsafe {
            libc::prlimit(
                self.pid.0,
                resource,
                &rlimit {
                    rlim_cur: limit,
                    rlim_max: limit,
                },
                ptr::null_mut(),
            )
        })
    }

    pub(super) fn set_options(
        &mut self,
        options: &ProcessOptions,
    ) -> io::Result<()> {
        // This method has exclusive access to [self], so concurrent access to
        // this group is not possible.
        assert_matches!(self.cgroup, None);

        #[attr_alias(memory_limit)]
        if let Some(memory_limit) = options.memory_limit {
            self.set_limit(RLIMIT_AS, memory_limit)?;
        }

        if let Some(termination_behavior) = options.termination_behavior {
            self.terminate_on_drop = true;
            match termination_behavior {
                TerminationBehavior::ForceRoot => {}
                TerminationBehavior::ForceTree => {
                    let cgroup = ControlGroup::root().and_then(|x| x.create());
                    // This is temporary.
                    if let Ok(cgroup) = cgroup {
                        let cgroup = self.cgroup.insert(cgroup);
                        cgroup
                            .config("cgroup.procs", &self.pid.0.to_string())?;
                    }
                }
            }
        }

        Ok(())
    }

    pub(super) fn wait(
        &mut self,
        time_limit: Option<Duration>,
    ) -> WaitResult<ExitStatus> {
        wait::wait(self, time_limit)
    }

    fn close_mut(&mut self) -> io::Result<()> {
        if self.terminate_on_drop {
            if let Some(cgroup) = &self.cgroup {
                cgroup.config("cgroup.kill", "1")?;
            } else {
                self.inner.kill()?;
            }
        }
        Ok(())
    }

    pub(super) fn close(mut self) -> io::Result<()> {
        self.close_mut()
    }
}

impl Drop for Process<'_> {
    fn drop(&mut self) {
        let _ = self.close_mut();
    }
}
