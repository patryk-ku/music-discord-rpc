// Share one wakeup descriptor between MPRIS, artwork and Discord. On other
// platforms retain the existing park/unpark mechanism.
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct Wake(std::sync::Arc<std::os::fd::OwnedFd>);

#[cfg(target_os = "linux")]
impl Wake {
    pub fn new() -> std::io::Result<Self> {
        use rustix::event::{eventfd, EventfdFlags};
        Ok(Self(
            eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC)?.into(),
        ))
    }
    pub fn notify(&self) {
        let _ = rustix::io::write(&*self.0, &1u64.to_ne_bytes());
    }
    pub fn wait(
        &self,
        timeout: std::time::Duration,
        socket: Option<&std::os::unix::net::UnixStream>,
    ) {
        use rustix::event::{poll, PollFd, PollFlags, Timespec};
        let wake = PollFd::new(&*self.0, PollFlags::IN);
        let limit = Timespec::try_from(timeout).ok();
        if let Some(stream) = socket {
            let _ = poll(
                &mut [wake, PollFd::new(stream, PollFlags::IN)],
                limit.as_ref(),
            );
        } else {
            let _ = poll(&mut [wake], limit.as_ref());
        }
        let _ = rustix::io::read(&*self.0, &mut [0u8; 8]);
    }
}

#[cfg(not(target_os = "linux"))]
#[derive(Clone)]
pub struct Wake(std::thread::Thread);

#[cfg(not(target_os = "linux"))]
impl Wake {
    pub fn new() -> std::io::Result<Self> {
        Ok(Self(std::thread::current()))
    }
    pub fn notify(&self) {
        self.0.unpark()
    }
}
