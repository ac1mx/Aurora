//! Time limits for Rhai scripts that run on the UI thread. Shared by plugins
//! and `theme.rhai`.
//!
//! The operation count alone doesn't bound time: one operation can copy a
//! large array, and some native functions block or build huge values. The
//! clock is checked before every operation, and the native functions one call
//! of which could run for long by itself are replaced.

use rhai::{Engine, EvalAltResult, ImmutableString, NativeCallContext, OptimizationLevel, Position};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Overruns older than this don't count towards suspending a script.
const STRIKE_WINDOW: Duration = Duration::from_secs(60);

/// The deadline of the script call that is running.
#[derive(Clone)]
pub struct TimeLimit {
    origin: Instant,
    /// Nanoseconds after `origin`.
    until: Arc<AtomicU64>,
}

impl TimeLimit {
    /// Give `engine` a deadline, set with [`start`](Self::start) before each call.
    pub fn install(engine: &mut Engine) -> Self {
        let limit = Self { origin: Instant::now(), until: Arc::new(AtomicU64::new(u64::MAX)) };
        let l = limit.clone();
        engine.on_progress(move |_| l.expired().then(|| "time limit".into()));

        // Compiling has no deadline, and the optimizer's time grows with the
        // square of the script's length: half a megabyte took 18 s.
        engine.set_optimization_level(OptimizationLevel::None);

        // Blocks the thread: no operation runs, so nothing would check the clock.
        const NO_SLEEP: &str = "sleep is not available: scripts run while Aurora draws its window";
        engine.register_fn("sleep", |_: i64| -> Result<(), Box<EvalAltResult>> { Err(NO_SLEEP.into()) });
        engine.register_fn("sleep", |_: f64| -> Result<(), Box<EvalAltResult>> { Err(NO_SLEEP.into()) });
        // Rhai checks the size of the result only once it exists: a 64 KiB
        // string can turn into 4 GiB in one call.
        engine.register_fn("replace", |ctx: NativeCallContext, s: &mut ImmutableString, find: ImmutableString, with: ImmutableString| {
            replace(&ctx, s, &find, &with)
        });
        engine.register_fn("replace", |ctx: NativeCallContext, s: &mut ImmutableString, find: ImmutableString, with: char| {
            replace(&ctx, s, &find, with.encode_utf8(&mut [0; 4]))
        });
        engine.register_fn("replace", |ctx: NativeCallContext, s: &mut ImmutableString, find: char, with: ImmutableString| {
            replace(&ctx, s, find.encode_utf8(&mut [0; 4]), &with)
        });
        limit
    }

    pub fn start(&self, budget: Duration) {
        self.until.store((self.origin.elapsed() + budget).as_nanos() as u64, Ordering::Relaxed);
    }

    pub fn expired(&self) -> bool {
        self.origin.elapsed().as_nanos() as u64 >= self.until.load(Ordering::Relaxed)
    }
}

fn replace(ctx: &NativeCallContext, s: &mut ImmutableString, find: &str, with: &str) -> Result<(), Box<EvalAltResult>> {
    if s.is_empty() {
        return Ok(());
    }
    let hits = s.matches(find).count();
    let max = ctx.engine().max_string_size();
    if max > 0 && s.len() - hits * find.len() + hits * with.len() > max {
        return Err(EvalAltResult::ErrorDataTooLarge("Length of string".into(), Position::NONE).into());
    }
    *s = s.replace(find, with).into();
    Ok(())
}

/// Whether a script was stopped for using too much time or too many operations.
pub fn is_overrun(e: &EvalAltResult) -> bool {
    matches!(e.unwrap_inner(), EvalAltResult::ErrorTerminated(..) | EvalAltResult::ErrorTooManyOperations(..))
}

/// Recent overruns of one script.
#[derive(Debug, Default)]
pub struct Strikes(VecDeque<Instant>);

impl Strikes {
    /// Record an overrun. Returns true once there were `max` within a minute.
    pub fn add(&mut self, max: usize) -> bool {
        let now = Instant::now();
        self.0.retain(|t| now.duration_since(*t) < STRIKE_WINDOW);
        self.0.push_back(now);
        self.0.len() >= max
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}
