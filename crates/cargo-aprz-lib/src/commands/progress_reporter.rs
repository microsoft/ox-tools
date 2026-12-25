// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt::{Debug, Formatter};
use core::num::NonZeroU8;
#[cfg(test)]
use core::sync::atomic::AtomicUsize;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::sync::{Arc, Mutex};

use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use owo_colors::OwoColorize as _;
use tick::{Clock, Stopwatch};
use tokio::task::JoinHandle;

use crate::facts::Progress;

type ProgressCallback = Box<dyn Fn() -> (u64, u64, String) + Send + Sync>;

/// Produces the draw target used once the bar becomes visible.
///
/// Production always renders to stderr; tests substitute a hidden target.
type DrawTargetFactory = Box<dyn Fn() -> ProgressDrawTarget + Send + Sync>;
type LineSink = Arc<dyn Fn(&str) + Send + Sync>;

/// Refresh rate for progress updates.
const REFRESHES_PER_SECOND: NonZeroU8 = NonZeroU8::new(10).expect("the progress refresh rate is non-zero");

fn refresh_interval() -> Duration {
    // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "both 1000 / 10 and 1001 / 10 truncate to the same 100 milliseconds")]
    Duration::from_millis(1_000 / u64::from(REFRESHES_PER_SECOND.get()))
}

const DETERMINATE_TEMPLATE: &str = "{prefix:>12} [{bar:25}] {msg}";
#[cfg_attr(
    not(any(test, feature = "internals")),
    expect(dead_code, reason = "progress style tests exercise indeterminate rendering")
)]
const INDETERMINATE_TEMPLATE: &str = "{prefix:>12} [{spinner}] {msg}";

struct DelayedProgressState {
    visible_after: Duration,
    started: Stopwatch,
    visible: AtomicBool,
    is_indeterminate: AtomicBool,
    phase_start_time: Mutex<Stopwatch>,
    #[cfg(test)]
    refreshes: AtomicUsize,
}

impl Debug for DelayedProgressState {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        let mut debug = f.debug_struct("DelayedProgressState");
        debug
            .field("visible_after", &self.visible_after)
            .field("started", &"<Stopwatch>")
            .field("visible", &self.visible)
            .field("is_indeterminate", &self.is_indeterminate)
            .field("phase_start_time", &"<Stopwatch>");
        #[cfg(test)]
        debug.field("refreshes", &self.refreshes);
        debug.finish()
    }
}

/// A progress bar that delays showing itself until a threshold is reached.
#[derive(Clone)]
pub struct ProgressReporter {
    bar: ProgressBar,
    state: Arc<DelayedProgressState>,
    message_callback: Arc<Mutex<ProgressCallback>>,
    refresh_task: Option<Arc<JoinHandle<()>>>,
    #[cfg(test)]
    make_draw_target: Arc<dyn Fn() -> ProgressDrawTarget + Send + Sync>,
    clock: Clock,
    #[cfg_attr(
        not(any(test, feature = "internals")),
        expect(dead_code, reason = "progress-line rendering remains covered by dedicated tests")
    )]
    line_sink: LineSink,
    use_colors: bool,
}

impl ProgressReporter {
    /// Create a new progress reporter.
    ///
    /// The progress bar will only become visible if operations continue beyond the delay threshold.
    /// When `use_colors` is false, progress bar chrome is rendered without ANSI styling.
    #[must_use]
    pub fn new(delay: Duration, use_colors: bool) -> Self {
        Self::with_draw_target(delay, use_colors, Box::new(stderr_draw_target))
    }

    /// Same as [`ProgressReporter::new`], but with a caller-supplied factory for the
    /// draw target that is installed once the bar becomes visible.
    fn with_draw_target(delay: Duration, use_colors: bool, make_draw_target: DrawTargetFactory) -> Self {
        Self::with_draw_target_and_line_sink(delay, use_colors, make_draw_target, Arc::new(|msg| eprintln!("{msg}")))
    }

    fn with_draw_target_and_line_sink(delay: Duration, use_colors: bool, make_draw_target: DrawTargetFactory, line_sink: LineSink) -> Self {
        Self::with_clock(delay, use_colors, make_draw_target, line_sink, Clock::new_tokio(), true)
    }

    fn with_clock(
        delay: Duration,
        use_colors: bool,
        make_draw_target: DrawTargetFactory,
        line_sink: LineSink,
        clock: Clock,
        automatic_refresh: bool,
    ) -> Self {
        let bar = ProgressBar::hidden();

        let state = Arc::new(DelayedProgressState {
            visible_after: delay,
            started: clock.stopwatch(),
            visible: AtomicBool::new(false),
            is_indeterminate: AtomicBool::new(false),
            phase_start_time: Mutex::new(clock.stopwatch()),
            #[cfg(test)]
            refreshes: AtomicUsize::new(0),
        });

        let message_callback = Arc::new(Mutex::new(Box::new(|| (0u64, 0u64, String::new())) as ProgressCallback));
        let make_draw_target: Arc<dyn Fn() -> ProgressDrawTarget + Send + Sync> = Arc::from(make_draw_target);
        Self {
            refresh_task: automatic_refresh.then(|| {
                Arc::new(tokio::spawn(refresh_task(
                    bar.clone(),
                    Arc::clone(&state),
                    Arc::clone(&message_callback),
                    Arc::clone(&make_draw_target),
                )))
            }),
            #[cfg(test)]
            make_draw_target,
            clock,
            bar,
            state,
            message_callback,
            line_sink,
            use_colors,
        }
    }

    #[cfg(test)]
    pub(super) fn controlled(delay: Duration, use_colors: bool, clock: Clock) -> Self {
        Self::with_clock(
            delay,
            use_colors,
            Box::new(ProgressDrawTarget::hidden),
            Arc::new(|_| panic!("no diagnostic lines are scripted")),
            clock,
            false,
        )
    }

    #[cfg(test)]
    fn refresh(&self) {
        refresh_frame(&self.bar, &self.state, &self.message_callback, &*self.make_draw_target);
    }
}

impl Progress for ProgressReporter {
    /// Set the prefix label for the progress bar (e.g., "Preparing", "Collecting").
    fn set_phase(&self, phase: &str) {
        self.bar.set_prefix(phase_prefix(phase, self.use_colors));
        *self.state.phase_start_time.lock().expect("lock poisoned") = self.clock.stopwatch();
    }

    /// Configure determinate progress reporting with a (total, current, message) callback.
    fn set_determinate(&self, callback: Box<dyn Fn() -> (u64, u64, String) + Send + Sync + 'static>) {
        *self.message_callback.lock().expect("lock poisoned") = callback;
        self.state.is_indeterminate.store(false, Ordering::Relaxed);
        self.bar.set_length(0);
        self.bar.set_position(0);
        self.bar.set_style(determinate_style());
    }

    /// Configure indeterminate progress reporting with a message-only callback.
    fn set_indeterminate(&self, callback: Box<dyn Fn() -> String + Send + Sync + 'static>) {
        *self.message_callback.lock().expect("lock poisoned") = Box::new(move || {
            let message = callback();
            (0, 0, message)
        });
        *self.state.phase_start_time.lock().expect("lock poisoned") = self.clock.stopwatch();
        self.state.is_indeterminate.store(true, Ordering::Relaxed);

        self.bar.set_style(indeterminate_style());
    }

    /// Print a message line without disrupting the progress indicator.
    fn println(&self, msg: &str) {
        let line_sink = Arc::clone(&self.line_sink);
        self.bar.suspend(|| line_sink(msg));
    }

    /// Finish and clear the progress indicator.
    fn done(&self) {
        if let Some(task) = &self.refresh_task {
            task.abort();
        }
        if self.state.visible.load(Ordering::Relaxed) {
            self.bar.finish_and_clear();
        }
    }

    fn use_colors(&self) -> bool {
        self.use_colors
    }
}

fn phase_prefix(phase: &str, use_colors: bool) -> String {
    if use_colors {
        format!("{}", phase.bold().cyan())
    } else {
        phase.to_owned()
    }
}

fn determinate_style() -> ProgressStyle {
    ProgressStyle::default_bar()
        .template(DETERMINATE_TEMPLATE)
        .expect("could not create progress bar style")
        .progress_chars("=> ")
}

#[cfg_attr(
    not(any(test, feature = "internals")),
    expect(dead_code, reason = "progress style tests exercise indeterminate rendering")
)]
fn indeterminate_style() -> ProgressStyle {
    ProgressStyle::default_spinner()
        .template(INDETERMINATE_TEMPLATE)
        .expect("could not create progress bar style")
        .tick_strings(&[
            ">                        ", // 1–4 chars padded with spaces to total 25 characters
            "=>                       ",
            "==>                      ",
            "===>                     ",
            " ===>                    ",
            "  ===>                   ",
            "   ===>                  ",
            "    ===>                 ",
            "     ===>                ",
            "      ===>               ",
            "       ===>              ",
            "        ===>             ",
            "         ===>            ",
            "          ===>           ",
            "           ===>          ",
            "            ===>         ",
            "             ===>        ",
            "              ===>       ",
            "               ===>      ",
            "                ===>     ",
            "                 ===>    ",
            "                  ===>   ",
            "                   ===>  ",
            "                    ===> ",
            "                     ===>",
            "                      ===",
            "                       ==",
            "                        =",
            "                         ",
            "                        <",
            "                       <=",
            "                      <==",
            "                     <===",
            "                    <=== ",
            "                   <===  ",
            "                  <===   ",
            "                 <===    ",
            "                <===     ",
            "               <===      ",
            "              <===       ",
            "             <===        ",
            "            <===         ",
            "           <===          ",
            "          <===           ",
            "         <===            ",
            "        <===             ",
            "       <===              ",
            "      <===               ",
            "     <===                ",
            "    <===                 ",
            "   <===                  ",
            "  <===                   ",
            " <===                    ",
            "<===                     ",
            "===                      ",
            "==                       ",
            "=                        ",
            "                         ",
        ])
}

impl Debug for ProgressReporter {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ProgressReporter")
            .field("bar", &self.bar)
            .field("state", &self.state)
            .field("message_callback", &"<callback>")
            .field("refresh_task", &"<task>")
            .field("make_draw_target", &"<callback>")
            .field("clock", &"<Clock>")
            .field("line_sink", &"<callback>")
            .field("use_colors", &self.use_colors)
            .finish()
    }
}

/// The draw target used in production once the bar becomes visible.
// Not covered: installing this target renders to the real stderr, which tests must not do.
#[cfg_attr(coverage_nightly, coverage(off))]
fn stderr_draw_target() -> ProgressDrawTarget {
    draw_target_with_rate(ProgressDrawTarget::stderr_with_hz)
}

fn draw_target_with_rate(make_target: impl FnOnce(u8) -> ProgressDrawTarget) -> ProgressDrawTarget {
    make_target(refreshes_per_second())
}

const fn refreshes_per_second() -> u8 {
    REFRESHES_PER_SECOND.get()
}

/// Background refresh task that periodically updates the progress bar.
async fn refresh_task(
    bar: ProgressBar,
    state: Arc<DelayedProgressState>,
    callback: Arc<Mutex<ProgressCallback>>,
    make_draw_target: Arc<dyn Fn() -> ProgressDrawTarget + Send + Sync>,
) {
    let mut interval = tokio::time::interval(refresh_interval());
    #[expect(clippy::infinite_loop, reason = "task runs until aborted")]
    loop {
        let _ = interval.tick().await;

        refresh_frame(&bar, &state, &callback, &*make_draw_target);
    }
}

fn refresh_frame(
    bar: &ProgressBar,
    state: &DelayedProgressState,
    callback: &Mutex<ProgressCallback>,
    make_draw_target: &dyn Fn() -> ProgressDrawTarget,
) {
    if !state.visible.load(Ordering::Relaxed) && state.visible_after <= state.started.elapsed() {
        state.visible.store(true, Ordering::Relaxed);
        bar.set_draw_target(make_draw_target());
    }

    if state.visible.load(Ordering::Relaxed) {
        let (length, position, mut message) = {
            let callback_guard = callback.lock().expect("lock poisoned");
            callback_guard()
        };

        // In indeterminate mode, prepend elapsed seconds to the message
        if state.is_indeterminate.load(Ordering::Relaxed) {
            bar.tick();
            let elapsed_secs = {
                let start_time = state.phase_start_time.lock().expect("lock poisoned");
                start_time.elapsed().as_secs()
            };
            message = format!("{elapsed_secs}s: {message}");
        }

        if length > 0 {
            bar.set_length(length);
            bar.set_position(position);
        }
        bar.set_message(message);
        #[cfg(test)]
        state.refreshes.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod miri_tests {
    use core::time::Duration;

    use super::{phase_prefix, refresh_interval, refreshes_per_second};

    #[test]
    fn refresh_interval_is_one_tenth_of_a_second() {
        assert_eq!(refresh_interval(), Duration::from_millis(100));
        assert_eq!(refreshes_per_second(), 10);
    }

    #[test]
    fn phase_prefix_follows_the_color_setting_without_host_detection() {
        assert_eq!(phase_prefix("Collecting", false), "Collecting");
        assert_eq!(phase_prefix("Collecting", true), "\u{1b}[36m\u{1b}[1mCollecting\u{1b}[0m\u{1b}[39m");
    }
}

#[cfg(test)]
#[cfg(not(miri))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use core::sync::atomic::Ordering;
    use core::time::Duration;
    use std::fmt::Debug;
    use std::io;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Mutex};

    use indicatif::{ProgressBar, ProgressDrawTarget, TermLike};
    use owo_colors::OwoColorize as _;
    use tick::ClockControl;
    use tokio::time::sleep;

    use super::{DrawTargetFactory, ProgressReporter, determinate_style, indeterminate_style, phase_prefix, refresh_interval};
    use crate::facts::Progress;

    /// In-memory terminal adapter that captures the progress bar's current frame without touching stderr.
    ///
    /// Clearing a line clears the captured frame, matching how the tests observe redraws.
    #[derive(Clone, Debug, Default)]
    struct CaptureTerm {
        contents: Arc<Mutex<String>>,
    }

    impl CaptureTerm {
        fn contents(&self) -> String {
            self.contents.lock().expect("capture lock is not poisoned").clone()
        }
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    impl TermLike for CaptureTerm {
        fn width(&self) -> u16 {
            80
        }

        fn move_cursor_up(&self, _n: usize) -> io::Result<()> {
            Ok(())
        }

        fn move_cursor_down(&self, _n: usize) -> io::Result<()> {
            Ok(())
        }

        fn move_cursor_right(&self, _n: usize) -> io::Result<()> {
            Ok(())
        }

        fn move_cursor_left(&self, _n: usize) -> io::Result<()> {
            Ok(())
        }

        fn write_line(&self, s: &str) -> io::Result<()> {
            let mut contents = self.contents.lock().expect("capture lock is not poisoned");
            contents.push_str(s);
            contents.push('\n');
            Ok(())
        }

        fn write_str(&self, s: &str) -> io::Result<()> {
            self.contents.lock().expect("capture lock is not poisoned").push_str(s);
            Ok(())
        }

        fn clear_line(&self) -> io::Result<()> {
            self.contents.lock().expect("capture lock is not poisoned").clear();
            Ok(())
        }

        fn flush(&self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A reporter whose visible draw target is hidden, so nothing ever reaches stderr.
    fn hidden_reporter(delay: Duration, use_colors: bool) -> ProgressReporter {
        let factory: DrawTargetFactory = Box::new(ProgressDrawTarget::hidden);
        ProgressReporter::with_draw_target(delay, use_colors, factory)
    }

    #[tokio::test]
    async fn reporter_starts_hidden() {
        let reporter = hidden_reporter(Duration::from_hours(1), false);
        assert!(reporter.bar.is_hidden());
        // Construction initializes both flags before returning; these loads publish no other state.
        // Relaxed is sufficient for observing their independent initial values.
        assert!(!reporter.state.visible.load(Ordering::Relaxed));
        assert!(!reporter.state.is_indeterminate.load(Ordering::Relaxed));
        reporter.done();
    }

    #[tokio::test]
    async fn callbacks_start_at_zero_and_indeterminate_callbacks_keep_zero_counts() {
        let reporter = hidden_reporter(Duration::from_hours(1), false);
        assert_eq!(
            reporter.message_callback.lock().expect("lock is not poisoned")(),
            (0, 0, String::new())
        );

        reporter.set_indeterminate(Box::new(|| "working".to_owned()));
        assert_eq!(
            reporter.message_callback.lock().expect("lock is not poisoned")(),
            (0, 0, "working".to_owned())
        );
        reporter.done();
    }

    #[tokio::test]
    async fn phase_changes_reset_elapsed_time() {
        let control = ClockControl::new();
        let reporter = ProgressReporter::controlled(Duration::from_hours(1), false, control.to_clock());
        control.advance(Duration::from_secs(10));
        reporter.set_phase("new phase");
        assert_eq!(
            reporter.state.phase_start_time.lock().expect("lock is not poisoned").elapsed(),
            Duration::ZERO
        );

        control.advance(Duration::from_secs(10));
        reporter.set_indeterminate(Box::new(|| "working".to_owned()));
        assert_eq!(
            reporter.state.phase_start_time.lock().expect("lock is not poisoned").elapsed(),
            Duration::ZERO
        );
        reporter.done();
    }

    /// Poll until `predicate` holds or the deadline passes, so tests don't depend on exact timing.
    ///
    /// Coverage is off because the post-loop timeout result is only reached when the machine
    /// stalls for five seconds, which no passing test run does.
    #[cfg_attr(coverage_nightly, coverage(off))]
    async fn wait_until(reporter: &ProgressReporter, predicate: impl Fn(&ProgressReporter) -> bool) -> bool {
        for _ in 0..200_u32 {
            if predicate(reporter) {
                return true;
            }
            sleep(Duration::from_millis(25)).await;
        }
        predicate(reporter)
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "requires tokio timers and threads")]
    async fn determinate_progress_becomes_visible_and_tracks_callback() {
        let reporter = hidden_reporter(Duration::from_millis(1), true);
        reporter.set_phase("Collecting");
        reporter.set_determinate(Box::new(|| (10, 4, "4/10 crates".to_owned())));

        assert!(wait_until(&reporter, |r| r.bar.message() == "4/10 crates").await);
        assert_eq!(phase_prefix("Collecting", true), reporter.bar.prefix());
        assert_eq!(Some(10), reporter.bar.length());
        assert_eq!(4, reporter.bar.position());
        assert!(reporter.state.visible.load(Ordering::Relaxed));
        assert!(!reporter.state.is_indeterminate.load(Ordering::Relaxed));
        assert!(reporter.use_colors());

        reporter.done();
    }

    #[tokio::test]
    async fn configured_styles_render_the_expected_chrome() {
        let determinate_term = CaptureTerm::default();
        let determinate = ProgressReporter::with_draw_target(
            Duration::ZERO,
            false,
            Box::new({
                let determinate_term = determinate_term.clone();
                move || ProgressDrawTarget::term_like(Box::new(determinate_term.clone()))
            }),
        );
        determinate.set_phase("Collecting");
        determinate.set_determinate(Box::new(|| (10, 4, "crates".to_owned())));
        assert!(wait_until(&determinate, |_| determinate_term.contents().contains("crates")).await);
        let rendered = determinate_term.contents();
        assert!(rendered.contains("Collecting ["), "{rendered:?}");
        assert!(rendered.contains("=>"), "{rendered:?}");
        determinate.done();

        let indeterminate_term = CaptureTerm::default();
        let indeterminate = ProgressReporter::with_draw_target(
            Duration::ZERO,
            false,
            Box::new({
                let indeterminate_term = indeterminate_term.clone();
                move || ProgressDrawTarget::term_like(Box::new(indeterminate_term.clone()))
            }),
        );
        indeterminate.set_phase("Fetching");
        indeterminate.set_indeterminate(Box::new(|| "data".to_owned()));
        assert!(wait_until(&indeterminate, |_| indeterminate_term.contents().contains("data")).await);
        let rendered = indeterminate_term.contents();
        assert!(rendered.contains("Fetching ["), "{rendered:?}");
        indeterminate.done();
    }

    #[test]
    fn style_adapters_preserve_the_requested_color_configuration() {
        for use_colors in [false, true] {
            for determinate in [false, true] {
                let terminal = CaptureTerm::default();
                let bar = ProgressBar::hidden();
                bar.set_style(if determinate { determinate_style() } else { indeterminate_style() });
                bar.set_prefix(phase_prefix("Collecting", use_colors));
                bar.set_message("style data");
                bar.set_length(10);
                bar.set_position(4);
                bar.set_draw_target(ProgressDrawTarget::term_like(Box::new(terminal.clone())));
                bar.tick();
                let rendered = terminal.contents();
                let prefix = if use_colors {
                    format!("{}", "Collecting".bold().cyan())
                } else {
                    "Collecting".to_owned()
                };
                assert!(rendered.contains(&prefix), "{rendered:?}");
                assert_eq!(rendered.contains("\u{1b}["), use_colors, "{rendered:?}");
                assert!(rendered.contains("style data"), "{rendered:?}");
            }
        }
    }

    #[test]
    fn production_draw_target_passes_the_exact_refresh_rate() {
        let target = super::draw_target_with_rate(|rate| {
            assert_eq!(rate, 10);
            ProgressDrawTarget::hidden()
        });
        assert!(target.is_hidden());
    }

    #[tokio::test]
    async fn refresh_loop_advances_only_indeterminate_animation() {
        let term = CaptureTerm::default();
        let control = ClockControl::new();
        let reporter = ProgressReporter::with_clock(
            Duration::ZERO,
            false,
            Box::new({
                let term = term.clone();
                move || ProgressDrawTarget::term_like(Box::new(term.clone()))
            }),
            Arc::new(|_| panic!("no diagnostic lines are scripted")),
            control.to_clock(),
            false,
        );
        reporter.set_indeterminate(Box::new(|| "working".to_owned()));
        reporter.refresh();
        assert_eq!(reporter.bar.message(), "0s: working");
        let spinner = |frame: String| {
            frame
                .split_once('[')
                .and_then(|(_, rest)| rest.split_once(']'))
                .expect("the indeterminate template contains a bracketed spinner")
                .0
                .to_owned()
        };
        let first_spinner = spinner(term.contents());
        control.advance(refresh_interval());
        reporter.refresh();
        assert_ne!(spinner(term.contents()), first_spinner, "the indeterminate spinner did not advance");

        reporter.set_determinate(Box::new(|| (10, 4, "steady".to_owned())));
        reporter.refresh();
        assert_eq!(reporter.bar.message(), "steady");
        let determinate_frame = term.contents();
        let completed = reporter.state.refreshes.load(Ordering::Relaxed);
        for _ in 0..2 {
            control.advance(refresh_interval());
            reporter.refresh();
        }
        assert_eq!(reporter.state.refreshes.load(Ordering::Relaxed), completed + 2);
        assert_eq!(term.contents(), determinate_frame, "determinate progress kept animating");
        reporter.done();
    }

    #[test]
    fn determinate_message_collapses_after_second_line_disappears() {
        let term = CaptureTerm::default();
        let message = Arc::new(Mutex::new("working\nWaiting on serde/code (retrying in 1s)".to_owned()));
        let control = ClockControl::new();
        let reporter = ProgressReporter::with_clock(
            Duration::ZERO,
            false,
            Box::new({
                let term = term.clone();
                move || ProgressDrawTarget::term_like(Box::new(term.clone()))
            }),
            Arc::new(|_| panic!("no diagnostic lines are scripted")),
            control.to_clock(),
            false,
        );
        reporter.set_determinate({
            let message = Arc::clone(&message);
            Box::new(move || (1, 0, message.lock().expect("test message lock is not poisoned").clone()))
        });

        reporter.refresh();
        let rendered = term.contents();
        assert!(rendered.contains("working"), "{rendered:?}");
        assert!(rendered.contains("Waiting on serde/code (retrying in 1s)"), "{rendered:?}");

        *message.lock().expect("test message lock is not poisoned") = "working".to_owned();
        reporter.refresh();
        let rendered = term.contents();
        assert!(rendered.contains("working"), "{rendered:?}");
        assert!(!rendered.contains("Waiting on"), "{rendered:?}");
        assert_eq!(rendered.lines().count(), 1, "{rendered:?}");
        reporter.done();
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "requires tokio timers and threads")]
    async fn determinate_progress_with_zero_length_leaves_bar_untouched() {
        let reporter = hidden_reporter(Duration::from_millis(1), false);
        reporter.set_determinate(Box::new(|| (0, 7, "warming up".to_owned())));

        assert!(wait_until(&reporter, |r| r.bar.message() == "warming up").await);
        assert_eq!(Some(0), reporter.bar.length());
        assert_eq!(0, reporter.bar.position());
        assert!(!reporter.use_colors());

        reporter.done();
    }

    #[tokio::test]
    async fn determinate_transition_resets_mode_and_position() {
        let reporter = hidden_reporter(Duration::from_hours(1), false);
        reporter.set_indeterminate(Box::new(|| "working".to_owned()));
        reporter.bar.set_position(7);

        reporter.set_determinate(Box::new(|| (1, 1, "done".to_owned())));

        assert!(!reporter.state.is_indeterminate.load(Ordering::Relaxed));
        assert_eq!(reporter.bar.position(), 0);
        reporter.done();
    }

    #[tokio::test]
    async fn one_item_progress_updates_length_and_position() {
        let reporter = hidden_reporter(Duration::ZERO, false);
        reporter.set_determinate(Box::new(|| (1, 1, "done".to_owned())));

        assert!(wait_until(&reporter, |item| item.bar.position() == 1).await);
        assert_eq!(reporter.bar.length(), Some(1));
        reporter.done();
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "requires tokio timers and threads")]
    async fn indeterminate_progress_prefixes_elapsed_seconds() {
        let reporter = hidden_reporter(Duration::from_millis(1), true);
        reporter.set_phase("Fetching");
        reporter.set_indeterminate(Box::new(|| "downloading".to_owned()));

        assert!(wait_until(&reporter, |r| r.bar.message().ends_with(": downloading")).await);
        let message = reporter.bar.message();
        let (elapsed, rest) = message.split_once(": ").expect("waited for a message containing a ': ' separator");
        assert_eq!("downloading", rest);
        assert!(elapsed.ends_with('s'), "expected an elapsed-seconds prefix, got {message}");
        assert!(
            elapsed.trim_end_matches('s').parse::<u64>().is_ok(),
            "unexpected prefix in {message}"
        );
        assert!(reporter.state.is_indeterminate.load(Ordering::Relaxed));

        reporter.done();
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "requires tokio timers and threads")]
    async fn indeterminate_progress_without_colors_uses_plain_template() {
        let reporter = hidden_reporter(Duration::from_millis(1), false);
        reporter.set_indeterminate(Box::new(|| "scanning".to_owned()));

        assert!(wait_until(&reporter, |r| r.bar.message().ends_with(": scanning")).await);

        reporter.done();
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "requires tokio timers and threads")]
    async fn bar_stays_hidden_until_the_delay_elapses() {
        let reporter = hidden_reporter(Duration::from_hours(1), true);
        reporter.set_phase("Preparing");
        reporter.set_determinate(Box::new(|| (5, 1, "1/5".to_owned())));

        sleep(refresh_interval() * 3 + Duration::from_millis(50)).await;

        assert!(!reporter.state.visible.load(Ordering::Relaxed));
        assert_eq!("", reporter.bar.message());

        // `done` on an invisible bar must not touch the bar.
        reporter.done();
        assert!(!reporter.state.visible.load(Ordering::Relaxed));
        assert!(!reporter.bar.is_finished(), "an invisible bar is aborted without being finished");
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "requires tokio timers and threads")]
    async fn println_and_debug_work_while_hidden() {
        let reporter = hidden_reporter(Duration::from_hours(1), false);
        reporter.println("a message");

        let debug = format!("{reporter:?}");
        assert!(debug.contains("ProgressReporter"), "unexpected debug output: {debug}");
        assert!(debug.contains("DelayedProgressState"), "unexpected debug output: {debug}");
        assert!(debug.contains("line_sink"), "unexpected debug output: {debug}");

        let cloned = reporter.clone();
        cloned.done();
        reporter.done();
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "requires tokio timers and threads")]
    async fn println_emits_each_line_through_the_configured_sink() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink_lines = Arc::clone(&lines);
        let reporter = ProgressReporter::with_draw_target_and_line_sink(
            Duration::from_hours(1),
            false,
            Box::new(ProgressDrawTarget::hidden),
            Arc::new(move |line| {
                sink_lines
                    .lock()
                    .expect("no test panics while holding the line sink lock")
                    .push(line.to_owned());
            }),
        );

        reporter.println("first");
        reporter.println("second");

        assert_eq!(
            *lines.lock().expect("no test panics while holding the line sink lock"),
            vec!["first".to_owned(), "second".to_owned()]
        );
        reporter.done();
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "requires tokio timers and threads")]
    async fn done_aborts_the_refresh_task() {
        let reporter = hidden_reporter(Duration::ZERO, true);
        reporter.set_determinate(Box::new(|| (1, 1, "done".to_owned())));
        assert!(wait_until(&reporter, |r| r.state.visible.load(Ordering::Relaxed)).await);
        assert!(!reporter.refresh_task.as_ref().unwrap().is_finished());

        reporter.done();

        assert!(wait_until(&reporter, |r| r.refresh_task.as_ref().unwrap().is_finished()).await);
        assert!(reporter.bar.is_finished(), "a visible bar is finished and cleared");
    }

    #[tokio::test]
    async fn draw_target_is_installed_only_once_after_becoming_visible() {
        let installations = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&installations);
        let reporter = ProgressReporter::with_draw_target(
            Duration::ZERO,
            false,
            Box::new(move || {
                observed.fetch_add(1, Ordering::Relaxed);
                ProgressDrawTarget::hidden()
            }),
        );
        reporter.set_determinate(Box::new(|| (1, 1, "done".to_owned())));
        assert!(wait_until(&reporter, |_| installations.load(Ordering::Relaxed) == 1).await);
        let completed = reporter.state.refreshes.load(Ordering::Relaxed);
        assert!(
            wait_until(&reporter, |r| r.state.refreshes.load(Ordering::Relaxed) >= completed + 2).await,
            "two refreshes did not complete after installing the draw target"
        );
        assert_eq!(installations.load(Ordering::Relaxed), 1);
        reporter.done();
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore = "requires tokio timers and threads")]
    async fn public_constructor_stays_hidden_for_a_long_delay() {
        let reporter = ProgressReporter::new(Duration::from_hours(1), true);
        assert!(reporter.use_colors());
        reporter.set_phase("Preparing");
        reporter.done();

        assert!(!reporter.state.visible.load(Ordering::Relaxed));

        let reporter = ProgressReporter::new(Duration::from_hours(1), false);
        assert!(!reporter.use_colors());
        reporter.done();
    }
}
