use std::panic;
use std::process::Child;
use std::thread;
use std::time::Duration;

use super::Control;
use super::ExitStatus;
use super::Output;
use super::PipeFilter;
use super::ProcessOptions;
use super::TerminationBehavior;
use super::WaitResult;
use super::imp;

mod pipe;
pub(super) use pipe::Pipe;

#[derive(Debug)]
struct Options {
    process: ProcessOptions,
    time_limit: Option<Duration>,
    strict_errors: bool,
    stdout_filter: Option<pipe::FilterWrapper>,
    stderr_filter: Option<pipe::FilterWrapper>,
}

pub(super) trait Process {
    type Result: AsRef<ExitStatus>;

    fn get(&mut self) -> &mut Child;

    #[expect(private_interfaces)]
    fn run_wait(&mut self, options: Options) -> WaitResult<Self::Result>;
}

impl Process for &mut Child {
    type Result = ExitStatus;

    fn get(&mut self) -> &mut Child {
        self
    }

    #[expect(private_interfaces)]
    fn run_wait(&mut self, options: Options) -> WaitResult<Self::Result> {
        let result = self.try_wait();
        if let Ok(Some(exit_status)) = result {
            return Ok(Some(exit_status.into()));
        }

        let mut handle = imp::Process::new(self);
        handle.set_options(&options.process)?;
        let result = handle.wait(options.time_limit);

        let mut next_result = handle.close();
        if options.process.termination_behavior.is_some() {
            next_result = next_result.and_then(|()| self.wait().map(|_| ()));
        }

        let result = result?;
        if options.strict_errors {
            next_result?;
        }

        result
            .map(|result| {
                self.try_wait().map(|std_result| {
                    ExitStatus::new(
                        result,
                        std_result.expect("missing exit status"),
                    )
                })
            })
            .transpose()
    }
}

impl Process for Child {
    type Result = Output;

    fn get(&mut self) -> &mut Child {
        self
    }

    #[expect(private_interfaces)]
    fn run_wait(&mut self, mut options: Options) -> WaitResult<Self::Result> {
        macro_rules! pipe {
            ( $pipe:ident , $filter:ident ) => {{
                let filter = options.$filter.take();
                self.$pipe.take().map(|x| Pipe::new(x.into(), filter))
            }};
        }

        let pipes =
            [pipe!(stdout, stdout_filter), pipe!(stderr, stderr_filter)];
        let reader =
            thread::Builder::new().spawn(move || imp::read2(pipes))?;

        (&mut &mut *self)
            .run_wait(options)?
            .map(|status| {
                reader
                    .join()
                    .unwrap_or_else(|x| panic::resume_unwind(x))
                    .map(|[stdout, stderr]| Output {
                        status,
                        stdout,
                        stderr,
                    })
            })
            .transpose()
    }
}

#[derive(Debug)]
pub(super) struct Buffer<P>
where
    P: Process,
{
    process: P,
    options: Options,
    terminate_for_timeout: bool,
}

#[attr_alias::eval]
impl<P> Buffer<P>
where
    P: Process,
{
    pub(super) const fn new(process: P) -> Self {
        Self {
            process,
            options: Options {
                process: ProcessOptions {
                    #[attr_alias(memory_limit)]
                    memory_limit: None,
                    termination_behavior: Some(TerminationBehavior::ForceRoot),
                },
                time_limit: None,
                stdout_filter: None,
                stderr_filter: None,
                strict_errors: false,
            },
            terminate_for_timeout: false,
        }
    }
}

#[attr_alias::eval]
impl<P> Control for Buffer<P>
where
    P: Process,
{
    type Result = P::Result;

    #[attr_alias(memory_limit, cfg(any(doc, *)))]
    #[inline]
    fn memory_limit(mut self, limit: usize) -> Self {
        self.options.process.memory_limit = Some(limit);
        self
    }

    #[inline]
    fn time_limit(mut self, limit: Duration) -> Self {
        self.options.time_limit = Some(limit);
        self
    }

    #[inline]
    fn strict_errors(mut self) -> Self {
        self.options.strict_errors = true;
        self
    }

    #[inline]
    fn terminate_for_timeout(mut self) -> Self {
        self.terminate_for_timeout = true;
        self
    }

    #[inline]
    fn termination_behavior(mut self, behavior: TerminationBehavior) -> Self {
        self.options.process.termination_behavior = Some(behavior);
        self
    }

    #[inline]
    fn stdout_filter<T>(mut self, filter: T) -> Self
    where
        Self: Control<Result = Output>,
        T: PipeFilter,
    {
        assert!(self.process.get().stdout.is_some(), "stdout is not piped");

        self.options.stdout_filter = Some(filter.into());
        self
    }

    #[inline]
    fn stderr_filter<T>(mut self, filter: T) -> Self
    where
        Self: Control<Result = Output>,
        T: PipeFilter,
    {
        assert!(self.process.get().stderr.is_some(), "stderr is not piped");

        self.options.stderr_filter = Some(filter.into());
        self
    }

    #[inline]
    fn wait(mut self) -> WaitResult<Self::Result> {
        let _ = self.process.get().stdin.take();
        if !self.terminate_for_timeout {
            self.options.process.termination_behavior = None;
        }
        self.process.run_wait(self.options)
    }
}
