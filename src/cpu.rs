use std::time::{Duration, Instant};

const BURST: Duration = Duration::from_millis(10);
const MAX_PAUSE: Duration = Duration::from_millis(10);

pub(super) struct Throttle {
    share: f64,
    credit: f64,
    wall: Instant,
    cpu: Duration,
}

impl Throttle {
    pub(super) fn new(share: f64) -> Self {
        Self {
            share,
            credit: BURST.as_secs_f64(),
            wall: Instant::now(),
            cpu: thread_cpu_time(),
        }
    }

    pub(super) fn pace(&mut self, deadline: Instant) -> Option<Duration> {
        let wall = Instant::now();
        let cpu = thread_cpu_time();
        let earned = self.share * wall.duration_since(self.wall).as_secs_f64();
        let consumed = cpu.saturating_sub(self.cpu).as_secs_f64();
        self.credit = (self.credit + earned - consumed).min(BURST.as_secs_f64());
        self.wall = wall;
        self.cpu = cpu;
        if self.credit >= 0.0 {
            return None;
        }
        let pause =
            Duration::from_secs_f64((-self.credit / self.share).min(MAX_PAUSE.as_secs_f64()))
                .min(deadline.saturating_duration_since(wall));
        (!pause.is_zero()).then_some(pause)
    }
}

pub(super) fn thread_cpu_time() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut time) } != 0 {
        return Duration::ZERO;
    }
    Duration::new(
        u64::try_from(time.tv_sec).unwrap_or_default(),
        u32::try_from(time.tv_nsec).unwrap_or_default(),
    )
}
