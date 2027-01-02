//! Async tasks. Foreground tasks run on the main thread, woken through Coffee;
//! background work runs on the system's dispatch queues. A test replaces both
//! with one queue and a clock that only moves when the test says so.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::future::Future;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------
// Task
// ---------------------------------------------------------------------------

struct Shared<T> {
    value: Option<T>,
    waker: Option<Waker>,
}

/// A value that arrives once.
struct Slot<T>(Arc<Mutex<Shared<T>>>);

impl<T> Clone for Slot<T> {
    fn clone(&self) -> Self {
        Slot(self.0.clone())
    }
}

impl<T> Slot<T> {
    fn new(value: Option<T>) -> Self {
        // A background task is only ever given values that are `Send`.
        #[allow(clippy::arc_with_non_send_sync)]
        Slot(Arc::new(Mutex::new(Shared { value, waker: None })))
    }

    fn fill(&self, value: T) {
        let waker = {
            let mut shared = lock(&self.0);
            shared.value = Some(value);
            shared.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn poll(&self, cx: &mut Context<'_>) -> Poll<T> {
        let mut shared = lock(&self.0);
        match shared.value.take() {
            Some(value) => Poll::Ready(value),
            None => {
                shared.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

enum Cancel {
    Foreground(Weak<Queue>, u64),
    Background(Arc<BackgroundTask>),
}

/// Running work. Dropping it stops the work; [`Task::detach`] lets it finish.
#[must_use = "dropping a task cancels it"]
pub struct Task<T> {
    slot: Slot<T>,
    cancel: Option<Cancel>,
}

impl<T> Task<T> {
    pub fn ready(value: T) -> Self {
        Task {
            slot: Slot::new(Some(value)),
            cancel: None,
        }
    }

    pub fn detach(mut self) {
        self.cancel = None;
    }
}

impl<T> Future for Task<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        self.slot.poll(cx)
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        match self.cancel.take() {
            Some(Cancel::Foreground(queue, id)) => {
                if let Some(queue) = queue.upgrade() {
                    queue.cancel(id);
                }
            }
            Some(Cancel::Background(task)) => task.cancel(),
            None => {}
        }
    }
}

/// One value from a system panel to the task waiting for it.
pub struct Receiver<T>(Slot<Option<T>>);

pub(crate) struct Sender<T>(Slot<Option<T>>);

pub(crate) fn oneshot<T>() -> (Sender<T>, Receiver<T>) {
    let slot = Slot::new(None);
    (Sender(slot.clone()), Receiver(slot))
}

/// The panel went away without an answer.
#[derive(Debug)]
pub struct Canceled;

impl<T> Sender<T> {
    pub fn send(self, value: T) {
        self.0.fill(Some(value));
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        let mut shared = lock(&self.0 .0);
        if shared.value.is_none() {
            shared.value = Some(None);
            let waker = shared.waker.take();
            drop(shared);
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }
}

impl<T> Future for Receiver<T> {
    type Output = Result<T, Canceled>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.0.poll(cx).map(|value| value.ok_or(Canceled))
    }
}

// ---------------------------------------------------------------------------
// The main thread's queue
// ---------------------------------------------------------------------------

type LocalFuture = Pin<Box<dyn Future<Output = ()>>>;

/// Ids of tasks that can go on. Wakers from any thread add to it.
struct Ready {
    ids: Mutex<VecDeque<u64>>,
    /// Ask Coffee to run the queue. Off in tests, which run it themselves.
    live: bool,
}

struct TaskWaker {
    id: u64,
    ready: Arc<Ready>,
}

impl Wake for TaskWaker {
    fn wake(self: Arc<Self>) {
        let first = {
            let mut ids = lock(&self.ready.ids);
            if ids.contains(&self.id) {
                return;
            }
            ids.push_back(self.id);
            ids.len() == 1
        };
        if first && self.ready.live {
            coffee::post(crate::backend::run_tasks);
        }
    }
}

/// The clock of a test, and who waits for it.
struct TestClock {
    start: Instant,
    elapsed: Cell<Duration>,
    timers: RefCell<Vec<(Duration, Slot<()>)>>,
}

pub(crate) struct Queue {
    tasks: RefCell<HashMap<u64, LocalFuture>>,
    ready: Arc<Ready>,
    next_id: Cell<u64>,
    /// Tasks currently being polled (a stack, in case `tick` is re-entered).
    running: RefCell<Vec<u64>>,
    cancelled: RefCell<HashSet<u64>>,
    test: Option<TestClock>,
}

impl Queue {
    fn new(test: bool) -> Rc<Self> {
        Rc::new(Queue {
            tasks: RefCell::default(),
            ready: Arc::new(Ready {
                ids: Mutex::default(),
                live: !test,
            }),
            next_id: Cell::new(0),
            running: RefCell::default(),
            cancelled: RefCell::default(),
            test: test.then(|| TestClock {
                start: Instant::now(),
                elapsed: Cell::new(Duration::ZERO),
                timers: RefCell::default(),
            }),
        })
    }

    fn spawn<T: 'static>(self: &Rc<Self>, future: impl Future<Output = T> + 'static) -> Task<T> {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        let slot = Slot::new(None);
        let done = slot.clone();
        let future: LocalFuture = Box::pin(async move { done.fill(future.await) });
        self.tasks.borrow_mut().insert(id, future);
        self.waker(id).wake();
        Task {
            slot,
            cancel: Some(Cancel::Foreground(Rc::downgrade(self), id)),
        }
    }

    fn waker(&self, id: u64) -> Waker {
        Waker::from(Arc::new(TaskWaker {
            id,
            ready: self.ready.clone(),
        }))
    }

    fn cancel(&self, id: u64) {
        if self.running.borrow().contains(&id) {
            self.cancelled.borrow_mut().insert(id);
        }
        // Dropped outside the borrow: the future may own other tasks.
        let task = self.tasks.borrow_mut().remove(&id);
        drop(task);
    }

    /// Run one ready task. False when there is none.
    pub fn tick(&self) -> bool {
        loop {
            let Some(id) = lock(&self.ready.ids).pop_front() else {
                return false;
            };
            let Some(mut task) = self.tasks.borrow_mut().remove(&id) else {
                continue;
            };
            self.running.borrow_mut().push(id);
            let waker = self.waker(id);
            let pending = task
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending();
            self.running.borrow_mut().pop();
            let cancelled = self.cancelled.borrow_mut().remove(&id);
            if pending && !cancelled {
                self.tasks.borrow_mut().insert(id, task);
            }
            return true;
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn run(&self) {
        while self.tick() {}
    }

    /// Run what is ready now. What those tasks wake waits for the next turn,
    /// so a busy task cannot keep the window from drawing. Returns whether any
    /// task ran.
    pub fn run_turn(&self) -> bool {
        let ready = lock(&self.ready.ids).len();
        let mut ran = false;
        for _ in 0..ready {
            if !self.tick() {
                break;
            }
            ran = true;
        }
        if !lock(&self.ready.ids).is_empty() {
            coffee::post(crate::backend::run_tasks);
        }
        ran
    }

    #[cfg(any(test, feature = "test-support"))]
    fn clock(&self) -> &TestClock {
        self.test.as_ref().expect("only a test moves the clock")
    }

    #[cfg(any(test, feature = "test-support"))]
    /// Move the clock to the next timer. False when nobody waits.
    fn advance_to_next_timer(&self) -> bool {
        let clock = self.clock();
        let next = clock.timers.borrow().iter().map(|(due, _)| *due).min();
        let Some(next) = next else { return false };
        clock.elapsed.set(next.max(clock.elapsed.get()));
        let (due, later) = clock
            .timers
            .take()
            .into_iter()
            .partition::<Vec<_>, _>(|(due, _)| *due <= next);
        clock.timers.borrow_mut().extend(later);
        for (_, slot) in due {
            slot.fill(());
        }
        true
    }

    #[cfg(any(test, feature = "test-support"))]
    fn advance(&self, by: Duration) {
        let clock = self.clock();
        let end = clock.elapsed.get() + by;
        loop {
            self.run();
            let next = clock.timers.borrow().iter().map(|(due, _)| *due).min();
            match next {
                Some(next) if next <= end => self.advance_to_next_timer(),
                _ => break,
            };
        }
        clock.elapsed.set(end);
    }
}

#[derive(Clone)]
pub struct ForegroundExecutor(pub(crate) Rc<Queue>);

impl ForegroundExecutor {
    pub(crate) fn new(test: bool) -> Self {
        ForegroundExecutor(Queue::new(test))
    }

    pub fn spawn<T: 'static>(&self, future: impl Future<Output = T> + 'static) -> Task<T> {
        self.0.spawn(future)
    }

    pub(crate) fn background(&self) -> BackgroundExecutor {
        BackgroundExecutor(self.0.clone())
    }
}

// ---------------------------------------------------------------------------
// Background work
// ---------------------------------------------------------------------------

type DispatchFn = extern "C" fn(*mut c_void);

extern "C" {
    fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut c_void;
    fn dispatch_async_f(queue: *mut c_void, context: *mut c_void, work: DispatchFn);
    fn dispatch_after_f(when: u64, queue: *mut c_void, context: *mut c_void, work: DispatchFn);
    fn dispatch_time(when: u64, delta: i64) -> u64;
}

fn global_queue() -> *mut c_void {
    const QOS_CLASS_USER_INITIATED: isize = 0x19;
    // SAFETY: a documented identifier, and flags that must be zero.
    unsafe { dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0) }
}

struct BackgroundTask {
    future: Mutex<Option<Pin<Box<dyn Future<Output = ()> + Send>>>>,
    cancelled: AtomicBool,
}

impl BackgroundTask {
    fn schedule(self: Arc<Self>) {
        extern "C" fn poll(context: *mut c_void) {
            // SAFETY: the pointer `schedule` made, given to this call alone.
            let task = unsafe { Arc::from_raw(context.cast::<BackgroundTask>()) };
            let dropped = {
                let mut future = lock(&task.future);
                if task.cancelled.load(Ordering::Acquire) {
                    future.take()
                } else {
                    let waker = Waker::from(task.clone());
                    let finished = future.as_mut().is_some_and(|f| {
                        f.as_mut().poll(&mut Context::from_waker(&waker)).is_ready()
                    });
                    if finished || task.cancelled.load(Ordering::Acquire) {
                        future.take()
                    } else {
                        None
                    }
                }
            };
            // Drop outside the mutex in case the future owns other tasks.
            drop(dropped);
        }
        // SAFETY: `poll` takes back the reference passed as its context.
        unsafe { dispatch_async_f(global_queue(), Arc::into_raw(self).cast_mut().cast(), poll) }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        // While it runs, the thread that runs it drops the future.
        let dropped = self.future.try_lock().ok().and_then(|mut f| f.take());
        drop(dropped);
    }
}

impl Wake for BackgroundTask {
    fn wake(self: Arc<Self>) {
        if !self.cancelled.load(Ordering::Acquire) {
            self.schedule();
        }
    }
}

#[derive(Clone)]
pub struct BackgroundExecutor(Rc<Queue>);

impl BackgroundExecutor {
    pub fn spawn<T: Send + 'static>(
        &self,
        future: impl Future<Output = T> + Send + 'static,
    ) -> Task<T> {
        if self.0.test.is_some() {
            return self.0.spawn(future);
        }
        let slot = Slot::new(None);
        let done = slot.clone();
        let task = Arc::new(BackgroundTask {
            future: Mutex::new(Some(Box::pin(async move { done.fill(future.await) }))),
            cancelled: AtomicBool::new(false),
        });
        task.clone().schedule();
        Task {
            slot,
            cancel: Some(Cancel::Background(task)),
        }
    }

    /// Done after `duration`.
    pub fn timer(&self, duration: Duration) -> Task<()> {
        let slot = Slot::new(None);
        match &self.0.test {
            Some(clock) => clock
                .timers
                .borrow_mut()
                .push((clock.elapsed.get() + duration, slot.clone())),
            None => {
                extern "C" fn fire(context: *mut c_void) {
                    // SAFETY: the box made below, given to this call alone.
                    let slot = unsafe { Box::from_raw(context.cast::<Slot<()>>()) };
                    slot.fill(());
                }
                let nanos = i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX);
                let context = Box::into_raw(Box::new(slot.clone())).cast();
                // SAFETY: `fire` takes back the box passed as its context.
                unsafe {
                    dispatch_after_f(dispatch_time(0, nanos), global_queue(), context, fire);
                }
            }
        }
        Task { slot, cancel: None }
    }

    pub fn now(&self) -> Instant {
        match &self.0.test {
            Some(clock) => clock.start + clock.elapsed.get(),
            None => Instant::now(),
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl BackgroundExecutor {
    pub fn advance_clock(&self, by: Duration) {
        self.0.advance(by);
    }

    pub fn run_until_parked(&self) {
        self.0.run();
    }

    /// Run one task. False when none is ready.
    pub fn tick(&self) -> bool {
        self.0.tick()
    }

    pub fn dispatcher(&self) -> &Self {
        self
    }

    pub fn as_test(&self) -> Option<&Self> {
        self.0.test.is_some().then_some(self)
    }

    pub fn advance_clock_to_next_timer(&self) -> bool {
        self.0.advance_to_next_timer()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn executors() -> (ForegroundExecutor, BackgroundExecutor) {
        let foreground = ForegroundExecutor::new(true);
        let background = foreground.background();
        (foreground, background)
    }

    #[test]
    fn a_task_waits_for_its_timer_and_for_background_work() {
        let (foreground, background) = executors();
        let log = Rc::new(RefCell::new(Vec::new()));
        foreground
            .spawn({
                let (log, background) = (log.clone(), background.clone());
                async move {
                    background.timer(Duration::from_secs(1)).await;
                    let sum = background.spawn(async { 1 + 2 }).await;
                    log.borrow_mut().push(sum);
                }
            })
            .detach();
        background.run_until_parked();
        background.advance_clock(Duration::from_millis(999));
        assert!(log.borrow().is_empty(), "the timer is not due yet");
        background.advance_clock(Duration::from_millis(1));
        assert_eq!(*log.borrow(), [3]);
    }

    #[test]
    fn dropping_a_task_stops_it_even_from_inside() {
        let (foreground, background) = executors();
        let ran = Rc::new(Cell::new(0));
        let own: Rc<RefCell<Option<Task<()>>>> = Rc::default();
        let task = foreground.spawn({
            let (ran, own, background) = (ran.clone(), own.clone(), background.clone());
            async move {
                ran.set(1);
                own.borrow_mut().take();
                background.timer(Duration::from_secs(1)).await;
                ran.set(2);
            }
        });
        *own.borrow_mut() = Some(task);
        background.advance_clock(Duration::from_secs(5));
        assert_eq!(ran.get(), 1, "the rest must not run");
        assert!(foreground.0.tasks.borrow().is_empty());
    }

    #[test]
    fn a_dropped_sender_tells_the_receiver() {
        let (foreground, background) = executors();
        let (sender, receiver) = oneshot::<u8>();
        let canceled = Rc::new(Cell::new(false));
        foreground
            .spawn({
                let canceled = canceled.clone();
                async move { canceled.set(receiver.await.is_err()) }
            })
            .detach();
        background.run_until_parked();
        drop(sender);
        background.run_until_parked();
        assert!(canceled.get());
    }

    #[test]
    fn real_background_work_runs_off_this_thread() {
        let background = ForegroundExecutor::new(false).background();
        let here = std::thread::current().id();
        let (tx, rx) = std::sync::mpsc::channel();
        background
            .spawn(async move { tx.send(std::thread::current().id()).unwrap() })
            .detach();
        let there = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_ne!(here, there);
    }

    #[test]
    fn cancelling_a_running_background_task_drops_its_future() {
        struct PendingOnce {
            entered: Option<std::sync::mpsc::Sender<()>>,
            release: std::sync::mpsc::Receiver<()>,
            waker: Arc<Mutex<Option<Waker>>>,
            dropped: Arc<AtomicBool>,
        }
        impl Future for PendingOnce {
            type Output = ();
            fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
                *lock(&self.waker) = Some(cx.waker().clone());
                if let Some(entered) = self.entered.take() {
                    let _ = entered.send(());
                    let _ = self.release.recv();
                }
                Poll::Pending
            }
        }
        impl Drop for PendingOnce {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::Release);
            }
        }

        let background = ForegroundExecutor::new(false).background();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let held_waker = Arc::new(Mutex::new(None));
        let dropped = Arc::new(AtomicBool::new(false));
        let task = background.spawn(PendingOnce {
            entered: Some(entered_tx),
            release: release_rx,
            waker: held_waker.clone(),
            dropped: dropped.clone(),
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Cancel while the background thread holds the future mutex.
        drop(task);
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_millis(250);
        while !dropped.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let was_dropped = dropped.load(Ordering::Acquire);
        drop(held_waker);
        assert!(
            was_dropped,
            "future must be dropped when cancelled during poll, even while a waker lives"
        );
    }

    #[test]
    fn cancelling_an_outer_task_during_reentrant_tick_stops_it() {
        let (foreground, background) = executors();
        let ran = Rc::new(Cell::new(0));
        let outer: Rc<RefCell<Option<Task<()>>>> = Rc::default();
        let task = foreground.spawn({
            let (ran, outer, foreground, background) = (
                ran.clone(),
                outer.clone(),
                foreground.clone(),
                background.clone(),
            );
            async move {
                ran.set(1);
                let inner = foreground.spawn({
                    let outer = outer.clone();
                    async move {
                        outer.borrow_mut().take();
                    }
                });
                // Re-entrantly poll the inner task, which cancels this outer task.
                assert!(foreground.0.tick());
                inner.detach();
                background.timer(Duration::from_secs(1)).await;
                ran.set(2);
            }
        });
        *outer.borrow_mut() = Some(task);
        background.advance_clock(Duration::from_secs(5));
        assert_eq!(ran.get(), 1, "outer task must stay cancelled");
        assert!(foreground.0.tasks.borrow().is_empty());
    }
}
