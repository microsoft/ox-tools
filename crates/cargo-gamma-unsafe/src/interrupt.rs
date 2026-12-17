// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Taking the children along when this process is interrupted.
//!
//! The handler path permits no allocation, locks, or calls that are not async-signal-safe. The
//! registry is therefore a fixed array of atomics rather than the obvious `Vec` behind a
//! `Mutex`, which a handler could deadlock against the very thread it interrupted.
//!
//! # The window a child spends unwatched
//!
//! A child is placed in a process group of its own by the spawn itself, and the id of that group
//! is the child's pid — which the parent only learns once the spawn has returned. There is
//! therefore an unavoidable window in which the group exists but is not registered. A handler that
//! ran in that window with no protocol to consult would scan the registry, find nothing, restore the
//! default disposition and re-raise: the parent dies of the signal and the unwatched child goes on
//! running in its own process group. Registering afterwards is no answer either, since the handler
//! scans each slot once and may have already passed the slot the registration lands in.
//!
//! [`spawning`] closes both. A spawner announces itself before it creates anything and reads the
//! interrupt state afterwards; a handler takes cleanup ownership before publishing the signal
//! and scanning. Sequentially consistent operations preserve the cancellation handshake:
//!
//! * The spawner sees the interrupt. It then either has not created its child yet, and does not,
//!   or has, and [`Spawning::watch`] kills the new group as it registers it.
//! * A spawner or another sweep still owns cleanup. The handler kills what it can see and returns
//!   **without** dying, handing fatal responsibility to the final cleanup owner.
//!
//! There is no interleaving in which the spawner believes the run is calm and the handler believes
//! nothing is being spawned, so no thread ever re-raises a terminal signal while an unwatched child
//! exists.
//!
//! No handler waits for another owner: it may have interrupted that owner on the same thread.
//! Ordinary lifecycle release, however, waits for sweeps holding extracted identities before
//! permitting reap or descriptor close. Clearing a slot does not revoke an already-extracted kill.
//!
//! The cost is that an interrupt arriving mid-spawn is delivered when that spawn finishes rather
//! than at once, and the alternative is the leak above. The width is whatever a caller holds the
//! window open for, not a property this module can enforce, so it places an obligation on callers
//! rather than making a promise: **hold a [`Spawning`] across as little as possible, and never
//! across work that cannot itself produce a child.** Held tightly — from immediately before the
//! spawn to immediately after the group is watched — it is a `fork` and an `exec` wide. Held
//! across containment setup, a stalled filesystem in that setup becomes a run that absorbs
//! `SIGINT`, `SIGTERM`, `SIGHUP` and `SIGQUIT` for as long as the stall lasts.

#[cfg(target_os = "linux")]
use core::any::type_name;
use core::fmt;
#[cfg(not(loom))]
use core::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::io;
use std::sync::OnceLock;

#[cfg(loom)]
use loom::sync::atomic::{AtomicI32, AtomicUsize, Ordering, fence};

#[cfg(target_os = "linux")]
use crate::cgroup::Cgroup;

/// How many children can be watched at once.
///
/// A run has one live child per worker, and workers are capped at the machine's parallelism.
/// A slot that cannot be claimed costs nothing but the guarantee this module adds, so the size
/// is generous rather than exact.
#[cfg(not(loom))]
const SLOTS: usize = 1024;
#[cfg(loom)]
// Every model registers at most one group and one cgroup. Extra empty slots
// add sweep interleavings without adding another watched identity.
const SLOTS: usize = 1;

/// How many children this module can watch at once.
///
/// Published because the guarantee is only as good as the supply: a caller running more children
/// than there are slots gets no diagnostic from [`Spawning::watch`] beyond a `None` that is easy to
/// discard, and an unwatched child is the leak this whole module exists to prevent. A caller that
/// chooses its own width is expected to bound it by this.
#[must_use]
pub const fn capacity() -> usize {
    SLOTS
}

/// The empty slot marker. No process group is ever zero from this process's point of view.
///
/// Not exported: it is the private encoding of a free slot, and [`watched`] is the only way any
/// other crate sees a slot's contents at all.
const EMPTY: i32 = 0;

/// What [`Registry::signal`] reads back while no terminal signal has arrived.
///
/// Zero is not a signal number, so it cannot be confused with one that has.
const CALM: i32 = 0;

/// Marks a registry that is stopping its watched processes.
///
/// Published in the same atomic word as the owner count, so final-close cannot mistake a later
/// interrupt's signal for one whose cleanup it just finished.
const STOPPING: usize = 1 << (usize::BITS - 1);
const OWNER_MASK: usize = STOPPING - 1;

/// The groups an interrupt takes with it, and the protocol that keeps a child from slipping past.
///
/// Separated from the process-wide [`REGISTRY`] it is normally reached through, and given the kill
/// it performs as a parameter, so that the protocol can be driven through its races by a test in a
/// chosen order. Signal timing is not something a test can choose; this is.
pub(crate) struct Registry {
    /// Process groups watched until their owning process tree releases the numeric identity.
    groups: [AtomicI32; SLOTS],

    /// Encoded cgroup kill descriptors watched until their owning cgroup is dropped.
    ///
    /// Stored separately because a process-group identifier may be released as soon as its leader
    /// is reaped, while descendants can remain inside the cgroup until the containment boundary is
    /// drained. Zero means empty; a descriptor is stored one greater so descriptor zero remains
    /// representable.
    cgroups: [AtomicI32; SLOTS],

    /// Sweeps currently using extracted identities or descriptors.
    handling: AtomicUsize,

    /// Spawn/sweep owner count in the low bits, with a sticky `STOPPING` flag in the high bit.
    ///
    /// The final owner takes responsibility without waiting: a handler may have interrupted
    /// another owner on this very thread, so waiting here would deadlock.
    owners: AtomicUsize,

    /// The signal a handler has begun acting on, or [`CALM`].
    ///
    /// Set on interruption and never cleared: a run that has begun dying of a signal does not stop.
    interrupted: AtomicI32,
}

/// A cgroup registration tied to the exact registry that accepted its kill descriptor.
#[cfg(target_os = "linux")]
pub(crate) struct CgroupWatch {
    pub(super) slot: usize,
    descriptor: i32,
    registry: &'static Registry,
}

#[cfg(target_os = "linux")]
impl CgroupWatch {
    pub(crate) fn release(self) {
        self.registry.release_cgroup(self.slot, self.descriptor);
    }
}

#[cfg(target_os = "linux")]
impl fmt::Debug for CgroupWatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct(type_name::<Self>())
            .field("slot", &self.slot)
            .field("descriptor", &self.descriptor)
            .finish_non_exhaustive()
    }
}

impl Registry {
    /// A registry watching nothing, on a run nothing has interrupted.
    #[cfg(not(loom))]
    const fn new() -> Self {
        Self {
            groups: [const { AtomicI32::new(EMPTY) }; SLOTS],
            cgroups: [const { AtomicI32::new(EMPTY) }; SLOTS],
            handling: AtomicUsize::new(0),
            owners: AtomicUsize::new(0),
            interrupted: AtomicI32::new(CALM),
        }
    }

    /// A registry watching nothing, on a loom execution.
    #[cfg(loom)]
    fn new() -> Self {
        Self {
            groups: core::array::from_fn(|_| AtomicI32::new(EMPTY)),
            cgroups: core::array::from_fn(|_| AtomicI32::new(EMPTY)),
            handling: AtomicUsize::new(0),
            owners: AtomicUsize::new(0),
            interrupted: AtomicI32::new(CALM),
        }
    }

    /// Acquires cleanup ownership before creating an unwatched group or publishing an interrupt.
    ///
    /// Sequentially consistent, and paired with the [`Registry::signal`] the caller performs next:
    /// together they are one half of the handshake described at the top of this module.
    fn open(&self) {
        let _previous = self.owners.fetch_add(1, Ordering::SeqCst);
        // Loom treats atomic SeqCst accesses as AcqRel; its supported SC fence makes this
        // store-fence-load handshake match production's real SeqCst ordering.
        #[cfg(loom)]
        fence(Ordering::SeqCst);
    }

    /// The signal a handler has begun acting on, or [`CALM`].
    fn signal(&self) -> i32 {
        self.interrupted.load(Ordering::SeqCst)
    }

    /// Closes a spawn window, and says what the caller must now die of.
    ///
    /// An interrupted window sweeps again before handing back cleanup ownership. `Some` means
    /// this was the final owner, with neither an unwatched spawn nor an unfinished sweep remaining.
    #[cfg(any(test, loom))]
    fn close<K: Fn(i32)>(&self, kill: &K) -> Option<i32> {
        self.close_with(kill, &|_descriptor| {})
    }

    fn close_with<K: Fn(i32), C: Fn(i32)>(&self, kill: &K, kill_cgroup: &C) -> Option<i32> {
        if self.signal() != CALM {
            self.sweep_with(kill, kill_cgroup);
        }

        self.finish()
    }

    /// Hands fatal responsibility to the last cleanup owner, never blocking a signal handler.
    fn finish(&self) -> Option<i32> {
        let previous = self.owners.fetch_sub(1, Ordering::SeqCst);
        let last = previous & OWNER_MASK == 1;
        (last && previous & STOPPING != 0).then(|| self.signal())
    }

    /// Starts watching a freshly created group, returning the slot it took.
    ///
    /// Kills the group there and then if a handler has already begun. That is what covers the
    /// second race: the handler scans each slot once, so a registration landing in a slot it has
    /// already passed would otherwise be seen by nobody. The group stays in its slot afterwards, so
    /// the sweep in [`Registry::close`] reaches it a second time — a group whose only member has
    /// just been killed and not yet reaped still pins its id, so the repeat cannot land elsewhere.
    fn claim<K: Fn(i32)>(&self, group: i32, kill: &K) -> Option<usize> {
        if group <= 1 {
            return None;
        }

        let slot = self
            .groups
            .iter()
            .position(|slot| slot.compare_exchange(EMPTY, group, Ordering::SeqCst, Ordering::SeqCst).is_ok());

        if self.signal() != CALM {
            kill(group);
        }

        slot
    }

    /// Stops watching a group, leaving a slot some other spawn has since claimed alone.
    ///
    /// Conditional on the group rather than unconditional, because a handler empties every slot as
    /// it kills, and a run that deferred its death goes on spawning: the slot a caller was given
    /// may already belong to somebody else by the time it is handed back, and clearing it would
    /// take that child out of the next sweep.
    ///
    /// Returning also quiesces sweeps that extracted this identity before the slot was cleared.
    fn release(&self, slot: usize, group: i32) {
        self.release_with(slot, group, || {});
    }

    fn release_with(&self, slot: usize, group: i32, waiting: impl FnMut()) {
        if let Some(entry) = self.groups.get(slot) {
            let _released = entry.compare_exchange(group, EMPTY, Ordering::SeqCst, Ordering::SeqCst);
        }

        // A sweep may already hold the extracted identity. Wait before callers can reap the
        // leader and let the OS reuse that numeric identity for an unrelated process.
        self.quiesce_with(waiting);
    }

    /// Called only by ordinary lifecycle code, never from a signal handler.
    fn quiesce_with(&self, mut waiting: impl FnMut()) {
        while self.handling.load(Ordering::SeqCst) != 0 {
            // #[gamma::skip(stmt.delete_call, reason = "Deleting the scripted progress notification prevents the outstanding sweep from completing; the observed mutant times out.", tag = "timeout")]
            waiting();
            // #[gamma::skip(stmt.delete_call, reason = "Yielding changes scheduling and CPU use, not the quiescence condition or the release-before-reuse contract.", tag = "non-contract")]
            #[cfg(not(loom))]
            std::thread::yield_now();
            #[cfg(loom)]
            loom::thread::yield_now();
        }
    }

    /// Watches an already-open cgroup kill switch for the lifetime of its owning cgroup.
    #[cfg(target_os = "linux")]
    fn claim_cgroup<C: Fn(i32)>(&self, descriptor: i32, kill: &C) -> Option<usize> {
        let encoded = descriptor.checked_add(1).filter(|encoded| *encoded > EMPTY)?;
        let slot = self
            .cgroups
            .iter()
            .position(|slot| slot.compare_exchange(EMPTY, encoded, Ordering::SeqCst, Ordering::SeqCst).is_ok());

        if self.signal() != CALM {
            kill(descriptor);
        }

        slot
    }

    /// Claims a process-group slot and its cgroup kill handle as one registration.
    #[cfg(target_os = "linux")]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn claim_with_cgroup<K: Fn(i32), C: Fn(i32)>(
        &'static self,
        group: i32,
        cgroup: &Cgroup,
        terminate_processes: &K,
        terminate_boundary: &C,
    ) -> Option<(usize, CgroupWatch)> {
        let slot = self.claim(group, terminate_processes)?;
        let Some(handle) = cgroup.kill_handle() else {
            self.release(slot, group);
            return None;
        };

        if cgroup.is_watched() {
            self.release(slot, group);
            return None;
        }

        let descriptor = handle.raw();
        let Some(cgroup_slot) = self.claim_cgroup(descriptor, terminate_boundary) else {
            self.release(slot, group);
            return None;
        };

        Some((
            slot,
            CgroupWatch {
                slot: cgroup_slot,
                descriptor,
                registry: self,
            },
        ))
    }

    /// Stops watching a cgroup descriptor and waits for a sweep that already took it.
    #[cfg(target_os = "linux")]
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub(crate) fn release_cgroup(&self, slot: usize, descriptor: i32) {
        self.release_cgroup_with(slot, descriptor, || {});
    }

    #[cfg(target_os = "linux")]
    fn release_cgroup_with(&self, slot: usize, descriptor: i32, waiting: impl FnMut()) {
        if let Some(entry) = self.cgroups.get(slot)
            && let Some(encoded) = descriptor.checked_add(1)
        {
            let _released = entry.compare_exchange(encoded, EMPTY, Ordering::SeqCst, Ordering::SeqCst);
        }

        self.quiesce_with(waiting);
    }

    /// One pass of the signal handler, and whether it may go on to die of the signal.
    ///
    /// `None` transfers responsibility to an outstanding spawn or sweep owner. It must finish
    /// its effects before the final owner can re-raise, even if all registry slots are now empty.
    #[cfg(any(test, loom))]
    fn interrupt<K: Fn(i32)>(&self, signal: i32, kill: &K) -> Option<i32> {
        self.interrupt_with(signal, kill, &|_descriptor| {})
    }

    fn interrupt_with<K: Fn(i32), C: Fn(i32)>(&self, signal: i32, kill: &K, kill_cgroup: &C) -> Option<i32> {
        self.open();
        let _previous = self.interrupted.swap(signal, Ordering::SeqCst);
        let _previous = self.owners.fetch_or(STOPPING, Ordering::SeqCst);

        self.sweep_with(kill, kill_cgroup);

        self.finish()
    }

    fn sweep_with<K: Fn(i32), C: Fn(i32)>(&self, kill: &K, kill_cgroup: &C) {
        let _active = self.handling.fetch_add(1, Ordering::SeqCst);

        for entry in &self.groups {
            let group = entry.swap(EMPTY, Ordering::SeqCst);
            if group > EMPTY {
                kill(group);
            }
        }

        for entry in &self.cgroups {
            let encoded = entry.swap(EMPTY, Ordering::SeqCst);

            if encoded > EMPTY {
                kill_cgroup(encoded - 1);
            }
        }

        let _active = self.handling.fetch_sub(1, Ordering::SeqCst);
    }

    /// What a slot currently holds, or zero for one that is free.
    fn holding(&self, slot: usize) -> i32 {
        // #[gamma::skip(fallback.map_or_to_default, reason = "The fallback EMPTY is the i32 default zero; map_or_default preserves both present and absent results.", tag = "equivalent")]
        self.groups.get(slot).map_or(EMPTY, |entry| entry.load(Ordering::SeqCst))
    }

    #[cfg(all(test, target_os = "linux"))]
    fn holding_cgroup(&self, slot: usize) -> Option<i32> {
        self.cgroups.get(slot).and_then(|entry| {
            let encoded = entry.load(Ordering::SeqCst);
            (encoded > EMPTY).then(|| encoded - 1)
        })
    }
}

/// The run's registry, which every signal handler and every spawn shares.
#[cfg(not(loom))]
static REGISTRY: Registry = Registry::new();

#[cfg(loom)]
loom::lazy_static! {
    static ref REGISTRY: Registry = Registry::new();
}

fn registry() -> &'static Registry {
    &REGISTRY
}

/// Guards installing the handlers, which must happen exactly once.
static ARMED: OnceLock<Result<(), i32>> = OnceLock::new();

/// The signals that end a run and must take its children with them.
///
/// The three a terminal or a supervisor sends to stop something, plus `SIGQUIT`, which a terminal
/// sends from a keystroke of its own and which would otherwise walk straight past the registry:
/// containment puts every child in a group the terminal cannot reach, so a signal this module does
/// not handle kills the run and leaves the whole subtree alive. `SIGKILL` and `SIGSTOP` cannot be
/// handled at all, and `SIGPIPE` need not be, because it ends no run — a closed pipe surfaces as a
/// write error on the thread that owns the stream.
const TERMINAL: [i32; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];

/// Installs every terminal handler with the supplied registration operation.
fn install_with(mut install: impl FnMut(i32, &libc::sigaction) -> Result<(), i32>) -> Result<(), i32> {
    // C spells a signal handler as an integer, which is what `sa_sigaction` holds, so the
    // pointer has to be widened into one. There is no other way to say this.
    #[expect(clippy::fn_to_numeric_cast_any, reason = "the C signal API takes a handler as an integer")]
    let target: libc::sighandler_t = handler as extern "C" fn(i32) as usize;

    for signal in TERMINAL {
        // SAFETY: `sigaction` is being asked only to read a fully initialised `sigaction`
        // struct and install it for a valid signal number, which is its whole contract. The
        // struct is zeroed first because it carries platform-specific padding and, on Linux, a
        // restorer field that must not be given a stale value; every field this code depends
        // on is written explicitly afterwards.
        //
        // `sigaction` rather than `signal` because POSIX leaves two properties of `signal`
        // unspecified that this protocol depends on. The disposition must survive delivery: a
        // handler that deferred its death because a spawn window was open has to still be
        // installed when the next signal arrives, or the second `Ctrl-C` kills the run by the
        // default action and leaves every contained child alive — the exact leak this module
        // exists to prevent. And the signal must be blocked for the duration of the handler,
        // which is what makes the re-raise in `die` land after the default disposition is
        // restored rather than re-entering the handler. Both are guaranteed here rather than
        // inherited from whichever semantics the platform's `signal` happens to have.
        let mut action: libc::sigaction = unsafe { core::mem::zeroed() };

        action.sa_sigaction = target;
        action.sa_flags = libc::SA_RESTART;

        // SAFETY: `sigemptyset` initializes the signal set through the pointer it is given,
        // which addresses the fully owned local above. The zeroing before it is not enough on
        // its own: the representation of an empty set is the platform's business, not this
        // module's.
        let _emptied = unsafe { libc::sigemptyset(&raw mut action.sa_mask) };

        for blocked in TERMINAL {
            // SAFETY: the set was initialised immediately above and is addressed through the
            // same fully owned local, and every signal named is a valid number. The mask ends
            // up blocking the whole terminal set for the duration of the handler, so a second
            // interrupt cannot re-enter it and race the sweep against itself; it is delivered
            // when the handler returns, by which point `die` has either run or deliberately
            // deferred.
            let _added = unsafe { libc::sigaddset(&raw mut action.sa_mask, blocked) };
        }

        install(signal, &action)?;
    }

    Ok(())
}

/// Installs the handlers, the first time anything is contained.
///
/// # Errors
///
/// Returns the operating system error from the first handler that could not be installed. Callers
/// must refuse to spawn: continuing would leave a subtree that an interrupt cannot reap.
pub fn arm() -> io::Result<()> {
    let installed = ARMED.get_or_init(|| {
        install_with(|signal, action| {
            // SAFETY: `action` is fully initialised and the null third argument discards the old
            // disposition. The installed handler calls only async-signal-safe functions.
            let result = unsafe { libc::sigaction(signal, core::ptr::from_ref(action), core::ptr::null_mut()) };

            map_sigaction_result(result, &io::Error::last_os_error())
        })
    });

    arm_result(*installed)
}

/// The decision behind one `sigaction` call in [`arm`], taking the return code and the error
/// `errno` left behind rather than making the real call, so both outcomes — including the
/// `errno`-less case a synthetic `io::Error` can produce but a real `sigaction` failure on this
/// host cannot, since every signal `install_with` registers is a valid, catchable one — can be
/// driven directly.
fn map_sigaction_result(result: i32, last_os_error: &io::Error) -> Result<(), i32> {
    if result == 0 {
        Ok(())
    } else {
        Err(last_os_error.raw_os_error().unwrap_or(libc::EIO))
    }
}

/// The decision behind [`arm`], taking the cached installation result rather than reading it from
/// [`ARMED`], so both the success and failure the `OnceLock` can only ever cache once per process
/// can each be driven directly.
fn arm_result(cached: Result<(), i32>) -> io::Result<()> {
    match cached {
        Ok(()) => Ok(()),
        Err(errno) => Err(io::Error::from_raw_os_error(errno)),
    }
}

/// Opens the window in which a child may exist without its group being watched.
///
/// Taken before the child is created and surrendered once its group has been registered, which is
/// what stops an interrupt arriving in between from killing this process and leaving the child
/// behind. [`Spawning::interrupted`] must be consulted before anything is created: it is the
/// spawner's half of the handshake, and a caller that sees it set has been told that this process
/// may die at any moment and must create nothing.
#[must_use = "the window closes as soon as this is dropped, which reopens the race it exists to close"]
pub fn spawning() -> Spawning {
    let registry = registry();
    // #[gamma::skip(stmt.delete_call, reason = "This wrapper opens the process-global registry; owned Registry tests exercise open/close semantics without sharing signal-handler state.", tag = "native-boundary")]
    registry.open();

    Spawning(registry)
}

/// Defers terminal termination while already-owned Linux processes may be suspended.
///
/// The existing handlers must be installed before calling this. Inspect [`Cleanup::interrupted`]
/// before suspending anything and at discovery/observation checkpoints. Complete retained
/// kill/resume effects before dropping the guard. This is not a general I/O or spawn guard:
/// an in-flight kernel operation and the finite retained-handle drain can delay termination.
#[cfg(target_os = "linux")]
#[must_use = "retained processes must be killed or resumed before cleanup ownership is released"]
pub fn cleanup() -> Cleanup {
    Cleanup::begin(registry())
}

/// Cleanup ownership protecting already-owned processes during a Linux suspension sweep.
///
/// Construct before retained-process guards, so their cleanup runs first during unwinding.
/// Dropping the last interrupted owner re-raises the registry's recorded terminal signal.
#[cfg(target_os = "linux")]
pub struct Cleanup(&'static Registry);

#[cfg(target_os = "linux")]
impl Cleanup {
    fn begin(registry: &'static Registry) -> Self {
        registry.open();
        Self(registry)
    }

    /// Whether a terminal signal has begun taking this run apart.
    ///
    /// Once true, start no new discovery or suspension and finish retained cleanup without
    /// observation polling or sleeps before releasing ownership.
    #[must_use]
    pub fn interrupted(&self) -> bool {
        self.0.signal() != CALM
    }

    fn finish_with(&self, group: &impl Fn(i32), cgroup: &impl Fn(i32), fatal: impl FnOnce(i32)) {
        if let Some(signal) = self.0.close_with(group, cgroup) {
            fatal(signal);
        }
    }
}

#[cfg(target_os = "linux")]
impl fmt::Debug for Cleanup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cleanup").field("interrupted", &self.interrupted()).finish()
    }
}

#[cfg(target_os = "linux")]
impl Drop for Cleanup {
    fn drop(&mut self) {
        self.finish_with(&kill_group, &kill_cgroup, die);
    }
}

/// A spawn in flight, and the window an interrupt must not end this process in.
///
/// Held from before the child is created until its group is watched. Dropping it closes the
/// window, and, when a handler found the window open and left the fatal half of the interrupt
/// behind, ends the process the way that handler would have.
pub struct Spawning(&'static Registry);

impl Spawning {
    /// Whether a terminal signal has already begun taking this run apart.
    ///
    /// A spawner that sees this must not create anything: process termination may occur at the next
    /// instruction, since nothing it is protecting exists yet.
    #[must_use]
    pub fn interrupted(&self) -> bool {
        self.0.signal() != CALM
    }

    /// Starts watching a freshly created group, returning the slot it took.
    ///
    /// Kills the group at once when the run is already being interrupted, because the handler that
    /// began it may have scanned this slot before it was claimed.
    /// The caller must keep the leader unreaped until [`forget`] returns.
    ///
    /// `None` means the group is **not** being watched — either its id is at most one, or
    /// every one of [`capacity`]'s slots is already taken. A caller that goes on to run a child it
    /// was given `None` for has a child no interrupt can reach, which is the leak this module
    /// exists to prevent, so the answer has to be acted on rather than stored.
    #[must_use]
    // #[gamma::skip(all, reason = "This wrapper registers in the process-global signal registry with native killers; owned Registry claim tests exercise policy without signalling fabricated groups.", tag = "native-boundary")]
    pub fn watch(&self, group: i32) -> Option<usize> {
        self.0.claim(group, &kill_group)
    }

    /// Watches a Linux cgroup alongside its process group for terminal interruption.
    ///
    /// The registration is discharged by the cgroup's own `Drop`, which waits for any handler
    /// sweep still using its descriptor before the owning `File` closes it. There is deliberately
    /// no way for a caller to hold, forget, or misorder that discharge: the cgroup is taken by
    /// unique reference so the slot can be recorded inside it, and from here on the registration
    /// lives exactly as long as the cgroup does, wherever the cgroup is moved to.
    ///
    /// `None` means the process group is not being watched, exactly as for [`Self::watch`], and
    /// nothing was registered for the cgroup either.
    #[cfg(target_os = "linux")]
    #[must_use]
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub fn watch_cgroup(&self, group: i32, cgroup: Option<&mut Cgroup>) -> Option<usize> {
        watch_cgroup_with(self.0, group, cgroup, &kill_group, &kill_cgroup)
    }
}

#[cfg(target_os = "linux")]
fn watch_cgroup_with<K: Fn(i32), C: Fn(i32)>(
    registry: &'static Registry,
    group: i32,
    cgroup: Option<&mut Cgroup>,
    group_killer: &K,
    cgroup_killer: &C,
) -> Option<usize> {
    let Some(cgroup) = cgroup else {
        return registry.claim(group, group_killer);
    };
    let (slot, watch) = registry.claim_with_cgroup(group, cgroup, group_killer, cgroup_killer)?;
    cgroup.watched_at(watch);
    Some(slot)
}

/// Says whether this window has already been overtaken by an interrupt, and nothing else.
///
/// Written out rather than derived because the registry behind it is a thousand atomic slots, and
/// nothing reading a diagnostic wants to be shown them.
impl fmt::Debug for Spawning {
    #[expect(clippy::renamed_function_params, reason = "`f` is less clear than `formatter`")]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Spawning")
            .field("interrupted", &self.interrupted())
            .finish()
    }
}

impl Drop for Spawning {
    fn drop(&mut self) {
        // #[gamma::skip(call_result.default, reason = "This close operates on the global registry and may re-raise a terminal signal; the same close algorithm is mutation-tested with owned registries and recording killers.", tag = "native-boundary")]
        if let Some(signal) = self.0.close_with(&kill_group, &kill_cgroup) {
            die(signal);
        }
    }
}

/// What a slot currently holds, or zero for one that is free.
///
/// Test support for the process-tree tests in `cargo-gamma-process`, which is a different crate and so
/// cannot reach a `#[cfg(test)]` item here.
#[must_use]
// #[gamma::skip(all, reason = "This adapter reads the process-global signal registry; owned holding tests cover slot selection without shared mutable test state.", tag = "native-boundary")]
pub fn watched(slot: usize) -> i32 {
    registry().holding(slot)
}

/// An isolated interrupt registry for cgroup lifetime tests.
///
/// Its killers are supplied by each operation, so fabricated process-group identifiers can never
/// reach the production `kill_group`.
#[cfg(all(test, target_os = "linux", not(miri)))]
#[derive(Clone, Copy)]
pub(crate) struct TestRegistry(&'static Registry);

#[cfg(all(test, target_os = "linux", not(miri)))]
impl fmt::Debug for TestRegistry {
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TestRegistry")
    }
}

#[cfg(all(test, target_os = "linux", not(miri)))]
impl TestRegistry {
    pub(crate) fn spawning() -> Self {
        let registry = Box::leak(Box::new(Registry::new()));
        registry.open();
        Self(registry)
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    pub(crate) fn watch_cgroup<K: Fn(i32), C: Fn(i32)>(
        self,
        group: i32,
        cgroup: &mut Cgroup,
        group_killer: &K,
        cgroup_killer: &C,
    ) -> Option<usize> {
        watch_cgroup_with(self.0, group, Some(cgroup), group_killer, cgroup_killer)
    }

    pub(crate) fn watched(self, slot: usize) -> i32 {
        self.0.holding(slot)
    }

    pub(crate) fn watch<K: Fn(i32)>(self, group: i32, kill_group: &K) -> Option<usize> {
        self.0.claim(group, kill_group)
    }

    pub(crate) fn watched_cgroup(self, slot: usize) -> Option<i32> {
        self.0.holding_cgroup(slot)
    }

    pub(crate) fn forget(self, slot: usize, group: i32) {
        self.0.release(slot, group);
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    pub(crate) fn release_cgroup(self, slot: usize, descriptor: i32) {
        self.0.release_cgroup(slot, descriptor);
    }

    pub(crate) fn claim_cgroup(self, descriptor: i32) -> Option<usize> {
        self.0.claim_cgroup(descriptor, &|_| panic!("the owned registry must remain calm"))
    }

    pub(crate) fn close<K: Fn(i32), C: Fn(i32)>(self, group_killer: &K, cgroup_killer: &C) -> Option<i32> {
        self.0.close_with(group_killer, cgroup_killer)
    }
}

/// Stops watching a group, leaving a slot some other spawn has since claimed alone.
///
/// The group is named as well as the slot because a slot is only ever this caller's while the
/// group it was claimed for is still in it: a handler empties every slot it kills, and a run that
/// deferred its own death goes on spawning into the slots that frees.
///
/// Waits for sweeps already holding an extracted identity before returning. Call only from ordinary
/// lifecycle code, before reaping the leader; this wait is not signal-handler-safe.
// #[gamma::skip(all, reason = "This adapter releases the process-global registry; owned Registry tests and Loom cover identity-aware release and quiescence.", tag = "native-boundary")]
pub fn forget(slot: usize, group: i32) {
    registry().release(slot, group);
}

/// Kills a process group, which is the only thing the registry does to the world outside itself.
fn kill_group(group: i32) {
    // SAFETY: `kill` is POSIX async-signal-safe, takes two integers and touches no caller memory.
    // `Registry::claim` admits only group ids greater than one, so negation is defined and cannot
    // select Linux's `kill(-1, ...)` broadcast.
    let _sent = unsafe { libc::kill(-group, libc::SIGKILL) };
}

/// Kills every process in a cgroup through an already-open `cgroup.kill` descriptor.
#[cfg_attr(coverage_nightly, coverage(off))]
// #[gamma::skip(all, reason = "This async-signal-safe adapter writes to a real owning cgroup descriptor; recording callbacks test registry decisions, not kernel write effects.", tag = "native-boundary")]
fn kill_cgroup(descriptor: i32) {
    // SAFETY: descriptors admitted here come from a live `Cgroup`, whose own `Drop` waits for every
    // active sweep before the owning `File` closes the descriptor, so it cannot have been closed or
    // reused while this write is in flight. `write` is POSIX async-signal-safe and reads one static
    // byte.
    let _sent = unsafe { libc::write(descriptor, b"1".as_ptr().cast(), 1) };
}

/// Dies of the signal that arrived, once every group this run started has been killed.
///
/// Re-raising rather than exiting is what makes the wait status right: a shell reports an
/// interrupted process by the signal that killed it, and a process that quietly exits instead
/// looks to every script above it like one that decided to stop.
///
/// Reached from the handler itself, and from the last spawner out of a window the handler found
/// open. Both are async-signal-safe, because the handler is the harder of the two cases and this
/// is written to it.
fn die(signal: i32) {
    // SAFETY: `signal` is async-signal-safe and is being asked only to restore the default
    // disposition for a valid signal number. `signal` rather than `sigaction` here because the
    // ambiguity that made `arm` use the latter does not arise: `SIG_DFL` means the same thing
    // under both sets of semantics, and there is no handler left whose persistence could matter.
    // Doing it first is what keeps the re-raise below from re-entering the handler forever.
    let _previous = unsafe { libc::signal(signal, libc::SIG_DFL) };

    // SAFETY: `raise` is async-signal-safe and touches no memory. The disposition is now the
    // default, so this ends the process with the status the signal implies. Reached from the
    // handler, the signal is blocked by the mask `arm` installed, so this stays pending until the
    // handler returns and is then taken by the default action; reached from the last spawner out
    // of a window, nothing is blocked and it is taken at once. Both end the process the same way.
    let _raised = unsafe { libc::raise(signal) };
}

/// Kills every watched group and then dies of the signal that arrived, unless a spawn is in flight.
///
/// A spawn in flight is a child this pass may not have been able to see, so the death is deferred
/// to the spawner rather than taken here — see the module documentation for why that is safe, and
/// why waiting for the spawn instead would deadlock whenever this handler is running on the very
/// thread performing it.
extern "C" fn handler(signal: i32) {
    // #[gamma::skip(call_result.default, reason = "The native handler uses the global registry and can terminate the harness; owned interrupt_with tests and Loom cover the same handoff algorithm safely.", tag = "native-boundary")]
    if let Some(fatal) = registry().interrupt_with(signal, &kill_group, &kill_cgroup) {
        die(fatal);
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod ownership_tests {
    use core::cell::RefCell;
    use std::sync::Barrier;
    use std::thread;

    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn cleanup_owner_defers_terminal_release_until_retained_effects_finish() {
        use core::mem::ManuallyDrop;
        use std::panic::{AssertUnwindSafe, catch_unwind};

        struct Retained<'a>(&'a RefCell<Vec<&'static str>>);
        impl Drop for Retained<'_> {
            fn drop(&mut self) {
                self.0.borrow_mut().push("resume");
            }
        }
        for signal in TERMINAL {
            for case in ["before-stop", "normal", "error", "unwind"] {
                let registry = Box::leak(Box::new(Registry::new()));
                let owner = ManuallyDrop::new(Cleanup::begin(registry));
                let events = RefCell::new(Vec::new());
                if case == "before-stop" {
                    assert_eq!(registry.interrupt(signal, &|_| panic!("no watched groups")), None);
                    assert!(owner.interrupted());
                    assert!(events.borrow().is_empty());
                } else {
                    assert!(!owner.interrupted());
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        let _retained = Retained(&events);
                        events.borrow_mut().push("stop");
                        assert_eq!(registry.interrupt(signal, &|_| panic!("no watched groups")), None);
                        assert!(owner.interrupted());
                        match case {
                            "unwind" => panic!("controlled cleanup unwind"),
                            "error" => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
                            _ => {
                                events.borrow_mut().push("kill");
                                Ok(())
                            }
                        }
                    }));
                    match case {
                        "unwind" => assert!(result.is_err()),
                        "error" => assert_eq!(result.unwrap().unwrap_err().kind(), io::ErrorKind::PermissionDenied),
                        _ => result.unwrap().unwrap(),
                    }
                    let expected = if case == "normal" {
                        vec!["stop", "kill", "resume"]
                    } else {
                        vec!["stop", "resume"]
                    };
                    assert_eq!(*events.borrow(), expected);
                }
                let fatal = core::cell::Cell::new(None);
                owner.finish_with(&|_| panic!("no watched groups"), &|_| panic!("no watched cgroups"), |signal| {
                    fatal.set(Some(signal));
                });
                assert_eq!(fatal.get(), Some(signal));
                assert_eq!(registry.owners.load(Ordering::SeqCst), STOPPING);
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cleanup_owner_preserves_other_owners_and_the_latest_terminal_signal() {
        use core::mem::ManuallyDrop;

        let registry = Box::leak(Box::new(Registry::new()));
        registry.open();
        let owner = ManuallyDrop::new(Cleanup::begin(registry));
        assert_eq!(format!("{:?}", *owner), "Cleanup { interrupted: false }");
        assert_eq!(registry.interrupt(libc::SIGINT, &|_| panic!("no watched groups")), None);
        assert_eq!(registry.interrupt(libc::SIGTERM, &|_| panic!("no watched groups")), None);
        assert_eq!(registry.close(&|_| panic!("no watched groups")), None);
        let fatal = core::cell::Cell::new(None);
        owner.finish_with(&|_| panic!("no watched groups"), &|_| panic!("no watched cgroups"), |signal| {
            fatal.set(Some(signal));
        });
        assert_eq!(fatal.get(), Some(libc::SIGTERM));
    }

    /// A registry and a record of every group it asked to have killed.
    ///
    /// Fake effects keep fabricated group identities away from the operating system.
    pub(super) fn recorded<T>(body: impl FnOnce(&Registry, &dyn Fn(i32), &RefCell<Vec<i32>>) -> T) -> T {
        let registry = Registry::new();
        let killed = RefCell::new(Vec::new());
        let kill = |group: i32| killed.borrow_mut().push(group);

        body(&registry, &kill, &killed)
    }

    #[test]
    fn release_quiesces_an_extracted_kill_before_reap_and_identity_reuse() {
        let registry = Registry::new();
        let slot = registry.claim(41, &|_| panic!("a calm claim must not kill")).expect("free slot");
        // Script an outstanding sweep; Loom separately explores real extraction/release schedules.
        registry.handling.store(1, Ordering::SeqCst);
        let mut notifications = 0;
        registry.release_with(slot, 41, || {
            notifications += 1;
            assert_eq!(notifications, 1, "release must stop waiting once the effect completes");
            assert_eq!(registry.holding(slot), EMPTY, "release clears admission before quiescing");
            assert_eq!(registry.handling.load(Ordering::SeqCst), 1);
            registry.handling.store(0, Ordering::SeqCst);
        });
        assert_eq!(notifications, 1, "release must observe the outstanding effect");
        assert_eq!(registry.handling.load(Ordering::SeqCst), 0);
        assert_eq!(registry.claim(41, &|_| panic!("a calm reuse must not kill")), Some(slot));
        registry.release_with(slot, 41, || panic!("a quiescent release must not wait"));
        assert_eq!(registry.holding(slot), EMPTY);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cgroup_release_quiesces_an_extracted_descriptor_before_close_and_reuse() {
        // SeqCst mirrors the registry, but callbacks fix this sequence; the Loom model covers
        // cross-thread descriptor extraction and release ordering.
        let registry = Registry::new();
        let slot = registry
            .claim_cgroup(17, &|_| panic!("a calm claim must not kill"))
            .expect("free slot");
        registry.handling.store(1, Ordering::SeqCst);
        let mut notifications = 0;
        registry.release_cgroup_with(slot, 17, || {
            notifications += 1;
            assert_eq!(
                registry.holding_cgroup(slot),
                None,
                "release must stop new descriptor admission first"
            );
            assert_eq!(registry.handling.load(Ordering::SeqCst), 1);
            registry.handling.store(0, Ordering::SeqCst);
        });
        assert_eq!(
            notifications, 1,
            "the owning file cannot close while a signal sweep holds its descriptor"
        );
        assert_eq!(registry.handling.load(Ordering::SeqCst), 0);
        assert_eq!(registry.claim_cgroup(17, &|_| panic!("a calm reuse must not kill")), Some(slot));
        registry.release_cgroup_with(slot, 17, || panic!("a quiescent release must not wait"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn releasing_one_cgroup_preserves_the_other_slot() {
        let registry = Registry::new();
        assert_eq!(registry.claim_cgroup(17, &|_| panic!("no interruption")), Some(0));
        assert_eq!(registry.claim_cgroup(23, &|_| panic!("no interruption")), Some(1));
        registry.release_cgroup(0, i32::MAX);
        registry.release_cgroup(SLOTS, 17);
        assert_eq!(
            registry.holding_cgroup(0),
            Some(17),
            "invalid releases must preserve the owning descriptor"
        );
        registry.release_cgroup(1, 23);
        assert_eq!(registry.holding_cgroup(0), Some(17));
        assert_eq!(registry.holding_cgroup(1), None);
        assert_eq!(registry.claim_cgroup(31, &|_| panic!("no interruption")), Some(1));
        assert_eq!(registry.holding_cgroup(1), Some(31));
    }

    #[test]
    fn a_nested_sweeper_defers_fatal_responsibility_without_waiting() {
        recorded(|registry, _kill, killed| {
            let _slot = registry.claim(41, &|_| {}).expect("free slot");
            let fatal = registry.interrupt(libc::SIGINT, &|group| {
                assert_eq!(registry.interrupt(libc::SIGTERM, &|_| panic!("already extracted")), None);
                assert!(killed.borrow().is_empty(), "the outer effect has not completed");
                killed.borrow_mut().push(group);
            });
            assert_eq!(*killed.borrow(), [41]);
            assert_eq!(fatal, Some(libc::SIGTERM));
        });
    }

    #[test]
    fn final_close_defers_to_an_interrupted_sweeper_without_waiting() {
        recorded(|registry, _kill, killed| {
            registry.open();
            let _slot = registry.claim(41, &|_| {}).expect("free slot");
            let fatal = registry.interrupt(libc::SIGINT, &|group| {
                assert_eq!(registry.close(&|_| panic!("already extracted")), None);
                assert!(killed.borrow().is_empty(), "close must not end the outstanding effect");
                killed.borrow_mut().push(group);
            });
            assert_eq!(*killed.borrow(), [41]);
            assert_eq!(fatal, Some(libc::SIGINT));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn nested_sweep_and_final_close_defer_to_an_extracted_cgroup_kill() {
        for final_close in [false, true] {
            let registry = Registry::new();
            if final_close {
                registry.open();
            }
            let _slot = registry.claim_cgroup(17, &|_| {}).expect("free descriptor slot");
            let completed = core::cell::Cell::new(false);
            let fatal = registry.interrupt_with(libc::SIGINT, &|_| {}, &|descriptor| {
                assert_eq!(descriptor, 17);
                let other = if final_close {
                    registry.close_with(&|_| {}, &|_| panic!("already extracted"))
                } else {
                    registry.interrupt_with(libc::SIGINT, &|_| {}, &|_| panic!("already extracted"))
                };
                assert_eq!(other, None);
                completed.set(true);
            });
            assert!(completed.get());
            assert_eq!(fatal, Some(libc::SIGINT));
        }
    }

    #[test]
    fn concurrent_owner_completion_hands_fatal_responsibility_to_exactly_one_owner() {
        let registry = Registry::new();
        registry.open();
        registry.open();
        assert_eq!(registry.interrupt(libc::SIGINT, &|_| panic!("no groups were registered")), None);
        let ready = Barrier::new(2);

        let results = thread::scope(|threads| {
            let complete = || {
                ready.wait();
                registry.close(&|_| panic!("no groups were registered"))
            };
            let first = threads.spawn(complete);
            let second = threads.spawn(complete);
            [first.join().expect("first owner"), second.join().expect("second owner")]
        });

        assert_eq!(results.iter().flatten().copied().collect::<Vec<_>>(), [libc::SIGINT]);
        assert_eq!(registry.owners.load(Ordering::SeqCst), STOPPING);
        assert_eq!(registry.handling.load(Ordering::SeqCst), 0);
    }
}

#[cfg(all(test, not(miri)))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use core::cell::RefCell;
    use core::sync::atomic::AtomicBool;
    use core::time::Duration;
    use std::io::{BufRead as _, BufReader};
    use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
    use std::process::{Command, Stdio};
    use std::sync::Mutex;
    use std::thread;
    use std::time::Instant;

    use super::ownership_tests::recorded;
    use super::*;

    fn run_process_case(case: &str) -> std::process::ExitStatus {
        let output = Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", "interrupt::tests::process_case", "--nocapture"])
            .env("CARGO_GAMMA_INTERRUPT_CASE", case)
            .output()
            .expect("run process case");
        if output.status.success() {
            assert!(
                String::from_utf8_lossy(&output.stdout).contains(&format!("interrupt process case {case} completed")),
                "the survivable process helper did not execute"
            );
        }
        output.status
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn process_case() {
        let Ok(case) = std::env::var("CARGO_GAMMA_INTERRUPT_CASE") else {
            return;
        };

        match case.as_str() {
            "drop" => {
                let registry = Box::leak(Box::new(Registry::new()));
                registry.open();
                assert_eq!(registry.interrupt(libc::SIGTERM, &|_| {}), None);
                drop(Spawning(registry));
            }
            "die" => {
                // SAFETY: installing SIG_IGN for a valid signal is process-local test setup.
                let _previous = unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
                die(libc::SIGTERM);
            }
            "handler" => handler(libc::SIGTERM),
            "handler-survivable" => {
                handler(libc::SIGCHLD);
                assert_eq!(registry().signal(), libc::SIGCHLD);
            }
            "handler-deferred-survivable" => {
                let spawning = spawning();
                handler(libc::SIGCHLD);
                assert_eq!(registry().signal(), libc::SIGCHLD);
                drop(spawning);
            }
            "reset" => verify_default_disposition_before_reraise(),
            other => panic!("unknown process case {other}"),
        }
        println!("interrupt process case {case} completed");
    }

    #[test]
    fn a_spawn_guard_reports_that_its_registry_was_interrupted() {
        let registry = Box::leak(Box::new(Registry::new()));
        registry.open();
        let spawning = Spawning(registry);

        assert_eq!(registry.interrupt(libc::SIGINT, &|_| {}), None);
        assert!(spawning.interrupted());

        core::mem::forget(spawning);
    }

    #[test]
    fn a_spawn_guard_debug_value_names_its_interrupted_state() {
        let registry = Box::leak(Box::new(Registry::new()));
        let spawning = Spawning(registry);

        assert_eq!(format!("{spawning:?}"), "Spawning { interrupted: false }");

        core::mem::forget(spawning);
    }

    #[test]
    fn dropping_the_last_interrupted_spawn_window_dies_of_that_signal() {
        assert_eq!(run_process_case("drop").signal(), Some(libc::SIGTERM));
    }

    /// `die` really performs both of its two operations — [`libc::signal`] then [`libc::raise`] —
    /// which the `"die"` and `"drop"` process cases above prove by dying for real, at the cost of
    /// their own coverage: a process that ends by an uncaught signal never flushes the profile data
    /// that would show these lines as reached.
    ///
    /// Driven directly here with `SIGCHLD` — a signal whose default disposition is to be ignored
    /// rather than to terminate — so the very same production function runs to completion and this
    /// process survives to report its result rather than dying of the signal under test. The
    /// assertion is that a handler installed beforehand is *not* the one that runs: `die` resets
    /// the disposition to the default before re-raising, so the caller's own handler must not still
    /// be installed by the time the raise lands.
    #[test]
    fn dying_resets_the_disposition_to_the_default_before_re_raising() {
        assert!(run_process_case("reset").success());
    }

    fn verify_default_disposition_before_reraise() {
        static DELIVERED: AtomicBool = AtomicBool::new(false);

        #[cfg_attr(coverage_nightly, coverage(off))]
        extern "C" fn record(_signal: i32) {
            DELIVERED.store(true, Ordering::SeqCst);
        }

        // C spells a signal handler as an integer, so the function has to be widened into one,
        // exactly as `install_with` does for the production handler.
        #[expect(clippy::fn_to_numeric_cast_any, reason = "the C signal API takes a handler as an integer")]
        let record_handler: libc::sighandler_t = record as extern "C" fn(i32) as usize;

        // SAFETY: installs a handler for a signal this test both owns for its whole process and
        // chooses because it cannot terminate the process by default.
        let _previous = unsafe { libc::signal(libc::SIGCHLD, record_handler) };

        die(libc::SIGCHLD);

        assert!(
            !DELIVERED.load(Ordering::SeqCst),
            "die() must reset the disposition to the default before re-raising, not leave the \
             caller's handler installed"
        );
    }

    /// The production handler, called directly with a survivable signal rather than through a real
    /// delivery, dies at once when nothing is spawning — the same real [`handler`] and [`die`] the
    /// `"handler"` process case exercises, but surviving to flush its own coverage because `SIGCHLD`
    /// is not fatal by default.
    #[test]
    fn the_production_handler_dies_of_a_survivable_signal_when_nothing_is_spawning() {
        assert!(run_process_case("handler-survivable").success());
    }

    /// The production handler defers to the spawner when a window is open, and the spawner —
    /// dropping the last one, exactly as [`Spawning::drop`] does in production — then dies of the
    /// deferred signal itself.
    ///
    /// This is the real module-level [`spawning`], [`handler`], and [`Spawning`] drop glue, with
    /// `SIGCHLD` standing in for the terminal signal a real interrupt would use, so that both halves
    /// of the handoff run for real and this process survives to report it.
    #[test]
    fn the_production_handler_defers_to_the_spawner_which_then_dies_itself() {
        assert!(run_process_case("handler-deferred-survivable").success());
    }

    #[test]
    fn dying_uses_exactly_the_requested_signal_even_when_it_was_ignored() {
        assert_eq!(run_process_case("die").signal(), Some(libc::SIGTERM));
    }

    #[test]
    fn the_handler_dies_of_exactly_the_signal_it_received() {
        assert_eq!(run_process_case("handler").signal(), Some(libc::SIGTERM));
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn killing_a_group_reaches_every_member_with_sigkill() {
        let mut child = Command::new("sh");
        let _grouped = child
            .args(["-c", "sleep 30 & echo $!; wait"])
            .process_group(0)
            .stdout(Stdio::piped());
        let mut child = child.spawn().expect("spawn group");
        let group = i32::try_from(child.id()).expect("pid fits");
        let mut output = BufReader::new(child.stdout.take().expect("stdout"));
        let mut line = String::new();

        let _read = output.read_line(&mut line).expect("descendant pid");
        let descendant = line.trim().parse::<i32>().expect("numeric pid");

        kill_group(group);

        let status = child.wait().expect("group leader");
        assert_eq!(status.signal(), Some(libc::SIGKILL));

        let deadline = Instant::now() + Duration::from_secs(2);
        // SAFETY: signal 0 performs an existence check on the pid and dereferences no pointers.
        while unsafe { libc::kill(descendant, 0) } == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }

        // SAFETY: signal 0 performs an existence check on the pid and dereferences no pointers.
        if unsafe { libc::kill(descendant, 0) } == 0 {
            // SAFETY: cleanup of the exact child pid printed by the shell above.
            let _cleaned = unsafe { libc::kill(descendant, libc::SIGKILL) };
            panic!("the descendant survived the group kill");
        }
    }

    /// Only a real process group can be watched, since the kill negates whatever it is given.
    #[test]
    fn only_positive_process_groups_can_be_watched() {
        recorded(|registry, kill, killed| {
            assert_eq!(registry.claim(EMPTY, &kill), None);
            assert_eq!(registry.claim(-1, &kill), None);
            assert_eq!(registry.claim(1, &kill), None);
            assert_eq!(registry.claim(i32::MIN, &kill), None);

            assert!(killed.borrow().is_empty(), "nothing that was refused may be signalled");
        });
    }

    /// A handler with nothing being spawned kills what it sees and dies of the signal itself.
    #[test]
    fn a_handler_that_finds_no_spawn_in_flight_dies_of_the_signal_itself() {
        recorded(|registry, kill, killed| {
            let _slot = registry.claim(4242, &kill).expect("a free slot");

            assert_eq!(registry.interrupt(libc::SIGINT, &kill), Some(libc::SIGINT));
            assert_eq!(*killed.borrow(), [4242], "the watched group had to go with it");
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_interrupt_kills_the_cgroup_paired_with_the_process_group() {
        let registry = Registry::new();
        let groups = RefCell::new(Vec::new());
        let cgroups = RefCell::new(Vec::new());
        let group_kill = |group| groups.borrow_mut().push(group);
        let cgroup_kill = |descriptor| cgroups.borrow_mut().push(descriptor);
        let _group_slot = registry.claim(4242, &group_kill).expect("a free group slot");
        let _cgroup_slot = registry.claim_cgroup(17, &cgroup_kill).expect("a free cgroup slot");

        assert_eq!(registry.interrupt_with(libc::SIGINT, &group_kill, &cgroup_kill), Some(libc::SIGINT));
        assert_eq!(*groups.borrow(), vec![4242]);
        assert_eq!(*cgroups.borrow(), vec![17]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn invalid_cgroup_descriptors_are_refused_without_claiming_a_slot() {
        let registry = Registry::new();
        for descriptor in [-1, -2, i32::MIN, i32::MAX] {
            assert_eq!(
                registry.claim_cgroup(descriptor, &|_| panic!("an invalid descriptor must not be killed")),
                None
            );
        }
        assert_eq!(registry.claim_cgroup(0, &|_| panic!("a calm registration must not kill")), Some(0));
        assert_eq!(registry.holding_cgroup(0), Some(0));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_cgroup_registered_after_interruption_is_killed_immediately() {
        let registry = Registry::new();
        assert_eq!(registry.interrupt_with(libc::SIGINT, &|_| {}, &|_| {}), Some(libc::SIGINT));
        let killed = RefCell::new(Vec::new());
        let slot = registry.claim_cgroup(17, &|descriptor| killed.borrow_mut().push(descriptor));
        assert_eq!(slot, Some(0));
        assert_eq!(*killed.borrow(), [17]);
        assert_eq!(registry.holding_cgroup(0), Some(17));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn holding_selects_the_requested_group_slot() {
        let registry = Registry::new();
        let first = registry.claim(11, &|_| panic!("no interruption"));
        let second = registry.claim(22, &|_| panic!("no interruption"));
        assert_eq!(first, Some(0));
        assert_eq!(second, Some(1));
        assert_eq!(registry.holding(0), 11);
        assert_eq!(registry.holding(1), 22);
        assert_eq!(registry.holding(SLOTS), EMPTY);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_old_owner_cannot_clear_a_reused_slots_cgroup() {
        let registry = Registry::new();
        let groups = RefCell::new(Vec::new());
        let cgroups = RefCell::new(Vec::new());
        let group_kill = |group| groups.borrow_mut().push(group);
        let cgroup_kill = |descriptor| cgroups.borrow_mut().push(descriptor);
        let _old_group = registry.claim(11, &group_kill).expect("a free group slot");
        let old = registry.claim_cgroup(17, &cgroup_kill).expect("a free cgroup slot");
        assert_eq!(registry.interrupt_with(libc::SIGINT, &group_kill, &cgroup_kill), Some(libc::SIGINT));

        let _new_group = registry.claim(22, &group_kill).expect("the handler returned a group slot");
        let new = registry.claim_cgroup(23, &cgroup_kill).expect("the handler returned a cgroup slot");
        registry.release_cgroup(old, 17);

        assert_eq!(registry.holding_cgroup(new), Some(23));
        registry.sweep_with(&group_kill, &cgroup_kill);
        assert!(cgroups.borrow().contains(&23), "the new owner's cgroup descriptor must survive");
    }

    /// A child created in the spawn window is killed even though no handler ever saw its group.
    ///
    /// The first of the two races, driven in the order that loses the child: the signal lands after
    /// the child exists and before anything has been told about it. The handler must not die there,
    /// because dying is what leaves the child behind.
    #[test]
    fn a_group_created_inside_the_spawn_window_is_still_killed() {
        recorded(|registry, kill, killed| {
            registry.open();

            assert_eq!(registry.signal(), CALM, "the spawner saw a calm run, so it created its child");

            assert_eq!(
                registry.interrupt(libc::SIGINT, &kill),
                None,
                "a handler must not die while a child may exist that it cannot see"
            );
            assert!(killed.borrow().is_empty(), "the new group was not in the registry to be found");

            let slot = registry.claim(4242, &kill).expect("a free slot");

            assert_eq!(registry.holding(slot), 4242);
            assert_eq!(*killed.borrow(), [4242], "the spawner has to kill what the handler could not see");

            assert_eq!(
                registry.close(&kill),
                Some(libc::SIGINT),
                "and then finish the death the handler deferred"
            );
        });
    }

    /// A registration landing in a slot the handler has already scanned is still killed.
    ///
    /// The second race. The handler walks the registry once, so a group claimed into a slot behind
    /// it is a group nothing in that pass will ever look at again.
    #[test]
    fn a_group_claimed_in_a_slot_the_handler_already_scanned_is_still_killed() {
        recorded(|registry, kill, killed| {
            registry.open();

            let scanned = registry.claim(11, &kill).expect("a free slot");

            assert_eq!(registry.interrupt(libc::SIGTERM, &kill), None, "a spawn was in flight");
            assert_eq!(*killed.borrow(), [11], "the handler kills what it can see, and empties the slot");

            // The very slot the pass above has already been through, which is what makes this the
            // race rather than a restatement of the test before it.
            assert_eq!(registry.claim(22, &kill), Some(scanned));
            assert_eq!(killed.borrow()[1], 22, "a group behind the scan still has to be reached");

            assert_eq!(registry.close(&kill), Some(libc::SIGTERM));
        });
    }

    /// Only the last spawner out of the window finishes the death, and it sweeps before it does.
    #[test]
    fn the_last_spawner_out_finishes_the_death_and_no_earlier_one_does() {
        recorded(|registry, kill, killed| {
            registry.open();
            registry.open();

            assert_eq!(registry.interrupt(libc::SIGHUP, &kill), None);

            let late = registry.claim(77, &kill).expect("a free slot");

            assert_eq!(
                registry.close(&kill),
                None,
                "a window still open is a child that may still be unwatched"
            );

            assert_eq!(registry.close(&kill), Some(libc::SIGHUP));
            assert_eq!(registry.holding(late), EMPTY, "the last one out sweeps what was registered since");
            assert!(killed.borrow().contains(&77));
        });
    }

    /// A spawn window closed on a run nothing interrupted dies of nothing.
    #[test]
    fn a_window_closed_on_a_calm_run_kills_nothing_and_dies_of_nothing() {
        recorded(|registry, kill, killed| {
            registry.open();

            let _slot = registry.claim(9, &kill).expect("a free slot");

            assert_eq!(registry.close(&kill), None);
            assert!(killed.borrow().is_empty(), "an ordinary spawn must survive its own window");
        });
    }

    /// A spawner that sees the interrupt before it creates anything is told so.
    ///
    /// The other side of the handshake: the handler got there first, saw nothing in flight and is
    /// free to end the process at any instruction, so this spawner must not create a child at all.
    #[test]
    fn a_spawner_that_arrives_after_the_handler_is_told_not_to_create_anything() {
        recorded(|registry, kill, _killed| {
            assert_eq!(registry.interrupt(libc::SIGINT, &kill), Some(libc::SIGINT));

            registry.open();

            assert_eq!(
                registry.signal(),
                libc::SIGINT,
                "the run is already dying, so nothing may be spawned"
            );
            assert_eq!(registry.close(&kill), Some(libc::SIGINT));
        });
    }

    /// A slot handed back after another spawn has claimed it leaves that spawn registered.
    ///
    /// A handler empties every slot it kills, and a deferred death means the run goes on spawning
    /// into those slots. An unconditional release would take the new child out of the next sweep.
    #[test]
    fn releasing_a_slot_another_spawn_has_since_claimed_leaves_it_alone() {
        recorded(|registry, kill, _killed| {
            let mine = registry.claim(11, &kill).expect("a free slot");

            registry.release(mine, 11);

            let theirs = registry.claim(22, &kill).expect("the same slot, now free");

            assert_eq!(theirs, mine);

            registry.release(mine, 11);

            assert_eq!(registry.holding(theirs), 22, "somebody else's registration must survive");
        });
    }

    /// Releasing a slot past the end of the registry does nothing, rather than panicking.
    #[test]
    fn releasing_an_out_of_range_slot_does_nothing() {
        recorded(|registry, _kill, _killed| {
            registry.release(usize::MAX, 1);

            assert_eq!(registry.holding(usize::MAX), EMPTY);
        });
    }

    /// The invariant the protocol exists to keep, under threads rather than a chosen order.
    ///
    /// One thread spawns and one interrupts, with no synchronization between them beyond the
    /// protocol itself. Two things must hold however the two are scheduled: the process still dies
    /// of the signal, and any group the spawner created was killed.
    ///
    /// What this cannot show is the handshake's memory ordering. Both announcements are
    /// read-modify-writes, which on this workstation's architecture are full barriers whatever
    /// ordering they are written with, so a weakened `Ordering` would still pass here and fail on a
    /// machine that reorders a store past a later load. The sequential consistency is required by
    /// the model rather than by the schedule; the deterministic tests above are what has teeth.
    #[test]
    fn parallel_shared_state_interrupt_claims_and_sweeps_leave_no_group_orphaned() {
        for round in 0..500 {
            let registry = Registry::new();
            let killed = Mutex::new(Vec::new());
            let kill = |group: i32| killed.lock().expect("the recorder").push(group);
            let died = AtomicI32::new(CALM);
            let group = 1000 + round;

            thread::scope(|threads| {
                let spawner = threads.spawn(|| {
                    registry.open();

                    // Exactly the shape of a real spawn: nothing is created once the run is known
                    // to be dying, and what is created is registered before the window closes.
                    let created = (registry.signal() == CALM).then(|| {
                        let _slot = registry.claim(group, &kill);

                        group
                    });

                    if let Some(signal) = registry.close(&kill) {
                        died.store(signal, Ordering::Relaxed);
                    }

                    created
                });

                let interrupter = threads.spawn(|| {
                    if let Some(signal) = registry.interrupt(libc::SIGINT, &kill) {
                        died.store(signal, Ordering::Relaxed);
                    }
                });

                interrupter.join().expect("the interrupting thread");

                let created = spawner.join().expect("the spawning thread");

                assert_eq!(died.load(Ordering::Relaxed), libc::SIGINT, "the signal was never acted on");

                if let Some(group) = created {
                    assert!(
                        killed.lock().expect("the recorder").contains(&group),
                        "a group created beside the interrupt outlived it"
                    );
                }
            });
        }
    }

    /// Exhaustion is reported, not swallowed, so a caller can refuse the child it cannot watch.
    ///
    /// The leak this guards: `claim` finds a free slot with `position`, which answers `None` when
    /// there is none. A caller that stores that `None` and runs the child anyway has a child no
    /// interrupt reaches. The signal has to exist for the caller to act on it, and it has to say
    /// exhaustion rather than, say, silently reusing the last slot and dropping the group already
    /// in it — so this asserts both that the answer is `None` and that nothing was killed to
    /// produce it.
    #[test]
    fn a_full_registry_refuses_the_group_it_cannot_watch() {
        recorded(|registry, kill, killed| {
            for group in 0..capacity() {
                let slot = registry.claim(i32::try_from(group).expect("the fixed slot index plus two fits i32") + 2, &kill);

                assert!(slot.is_some(), "slot {group} of {} was refused", capacity());
            }

            assert_eq!(registry.claim(9999, &kill), None, "a full registry accepted one more group");
            assert!(killed.borrow().is_empty(), "a refusal killed a group that was already watched");
            assert_eq!(registry.interrupt(libc::SIGINT, &kill), Some(libc::SIGINT));
            assert_eq!(
                *killed.borrow(),
                (2..=i32::try_from(capacity()).expect("the fixed registry capacity plus one fits i32") + 1).collect::<Vec<_>>(),
                "all fabricated identities must go only to this fake effect"
            );
        });
    }

    /// Every published slot is really usable, and releasing one really returns it to the supply.
    ///
    /// `capacity` is what bounds the run's width, so it understating or overstating the array both
    /// matter: understating wastes parallelism, overstating brings back the unwatched child.
    #[test]
    fn a_released_slot_returns_to_the_supply() {
        recorded(|registry, kill, _killed| {
            let mut taken = Vec::with_capacity(capacity());

            for group in 0..capacity() {
                let group = i32::try_from(group).expect("the fixed slot index plus two fits i32") + 2;

                taken.push((registry.claim(group, &kill).expect("a free slot"), group));
            }

            let (slot, group) = taken.pop().expect("the last claim");

            registry.release(slot, group);

            assert_eq!(registry.claim(9999, &kill), Some(slot), "the released slot was not reused");
        });
    }

    #[test]
    fn a_handler_registration_failure_is_returned() {
        let attempted = core::cell::Cell::new(0);
        let failure = install_with(|_signal, _action| {
            attempted.set(attempted.get() + 1);
            Err(libc::EPERM)
        })
        .expect_err("registration failure must not be discarded");

        assert_eq!(failure, libc::EPERM);
        assert_eq!(attempted.get(), 1, "installation must stop at the first unprotected signal");
    }

    /// `sigaction` returning zero is success, whatever `errno` happens to hold from an earlier,
    /// unrelated call — a successful return never touches it.
    #[test]
    fn a_successful_sigaction_result_is_ok_regardless_of_stale_errno() {
        assert_eq!(map_sigaction_result(0, &io::Error::from_raw_os_error(libc::EPERM)), Ok(()));
    }

    /// A non-zero return reports the operating-system error it left behind.
    #[test]
    fn a_failed_sigaction_result_reports_its_raw_os_error() {
        assert_eq!(
            map_sigaction_result(-1, &io::Error::from_raw_os_error(libc::EINVAL)),
            Err(libc::EINVAL)
        );
    }

    /// A non-zero return without a raw OS error — which a real `sigaction` failure never produces,
    /// since every signal this module installs is valid and catchable, but which the mapping still
    /// has to answer for — falls back to `EIO`.
    #[test]
    fn a_failed_sigaction_result_without_a_raw_os_error_falls_back_to_eio() {
        assert_eq!(map_sigaction_result(-1, &io::Error::other("no raw code")), Err(libc::EIO));
    }

    /// [`arm`]'s cached success is reported as success.
    #[test]
    fn a_cached_arm_success_is_reported_as_ok() {
        arm_result(Ok(())).expect("a cached success must be reported");
    }

    /// [`arm`]'s cached failure is reported with the exact `errno` it was cached with — the one
    /// outcome a live process cannot reliably reproduce a second time, since `ARMED` caches the
    /// very first result for the rest of the process and every real terminal signal installs
    /// successfully on this host.
    #[test]
    fn a_cached_arm_failure_is_reported_with_its_errno() {
        let error = arm_result(Err(libc::EPERM)).expect_err("a cached failure must be reported");

        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
    }

    /// Every terminal signal really is armed, with the two properties the protocol depends on.
    ///
    /// Read back from the kernel rather than from the array, because the array is the intent and
    /// this is the outcome. Three things are asserted and each is a leak if it is false:
    ///
    /// * the handler is installed for all four signals — one left unhandled kills the run by the
    ///   default action while every contained child, in a process group the terminal cannot reach,
    ///   goes on running;
    /// * the disposition is not reset on delivery — a handler that deferred because a spawn window
    ///   was open must still be installed when the second `Ctrl-C` arrives, or that second signal
    ///   is the one that kills the run, and it kills nothing else;
    /// * the whole terminal set is blocked for the duration of the handler — which is what makes
    ///   the re-raise in `die` land after `SIG_DFL` is restored, and what stops a second signal
    ///   re-entering the handler and racing the sweep against itself.
    ///
    /// `SA_RESTART` is asserted too: the `EINTR` reasoning elsewhere in the run depends on it, and
    /// nothing else in the tree would notice its absence until a wait somewhere returned early.
    #[test]
    fn every_terminal_signal_is_armed_to_survive_its_own_delivery() {
        arm().expect("terminal handlers can be installed");

        #[expect(clippy::fn_to_numeric_cast_any, reason = "the C signal API takes a handler as an integer")]
        let ours: libc::sighandler_t = handler as extern "C" fn(i32) as usize;

        for signal in TERMINAL {
            let mut installed = core::mem::MaybeUninit::<libc::sigaction>::zeroed();

            // SAFETY: `sigaction` is being asked to report the current disposition of a valid
            // signal number without changing it, which is what a null new-action pointer means.
            // The out pointer addresses a fully owned local of exactly the type it writes, so the
            // write is in bounds and correctly aligned, and it initializes the struct on success.
            let read = unsafe { libc::sigaction(signal, core::ptr::null(), installed.as_mut_ptr()) };

            assert_eq!(read, 0, "the disposition of signal {signal} could not be read back");

            // SAFETY: the buffer started zeroed, which is a valid `sigaction`, and the successful
            // call above wrote only valid field values over it. Some C libraries, such as musl,
            // leave fields they do not report untouched, so starting from zeroes is required.
            let installed = unsafe { installed.assume_init() };

            assert_eq!(installed.sa_sigaction, ours, "signal {signal} is not handled by this module");
            assert_ne!(
                installed.sa_flags & libc::SA_RESTART,
                0,
                "signal {signal} was armed without SA_RESTART"
            );
            assert_eq!(
                installed.sa_flags & libc::SA_RESETHAND,
                0,
                "signal {signal} was armed to reset its disposition on delivery"
            );

            for blocked in TERMINAL {
                // SAFETY: `sigismember` reads the set through the pointer it is given, which
                // addresses the initialised local above, and every signal named is a valid number.
                let member = unsafe { libc::sigismember(&raw const installed.sa_mask, blocked) };

                assert_eq!(member, 1, "signal {blocked} is not blocked while signal {signal} is handled");
            }
        }
    }
}

#[cfg(loom)]
pub(crate) mod loom_models {
    use core::cell::Cell;
    use std::sync::Arc;

    use loom::sync::atomic::{AtomicBool, Ordering};

    use super::Registry;

    /// An arbitrary positive process-group identifier, distinct from the registry's empty marker.
    const PROCESS_GROUP: i32 = 41;

    #[cfg(target_os = "linux")]
    pub fn a_cleanup_window_never_strands_a_stopped_process() {
        loom::model(|| {
            let registry = Arc::new(Registry::new());
            let stopped = Arc::new(AtomicBool::new(false));
            let fatal_chosen = Arc::new(AtomicBool::new(false));
            let handler = {
                let registry = Arc::clone(&registry);
                let stopped = Arc::clone(&stopped);
                let fatal_chosen = Arc::clone(&fatal_chosen);
                loom::thread::spawn(move || {
                    let result = registry.interrupt(libc::SIGINT, &|_| panic!("no watched groups"));
                    if result.is_some() {
                        assert!(!stopped.load(Ordering::SeqCst));
                        fatal_chosen.store(true, Ordering::SeqCst);
                    }
                    result
                })
            };
            registry.open();
            if registry.signal() == super::CALM {
                stopped.store(true, Ordering::SeqCst);
                assert!(
                    !fatal_chosen.load(Ordering::SeqCst),
                    "fatal termination cannot precede a later suspension"
                );
                loom::thread::yield_now();
                stopped.store(false, Ordering::SeqCst);
            }
            let released = registry.close(&|_| panic!("no watched groups"));
            if released.is_some() {
                assert!(!stopped.load(Ordering::SeqCst));
            }
            let handled = handler.join().expect("the modeled handler must preserve cleanup ownership");
            assert!(
                released.is_some() || handled.is_some(),
                "terminal responsibility must retain an owner"
            );
            assert!(released.into_iter().chain(handled).all(|signal| signal == libc::SIGINT));
        });
    }

    pub fn extracted_kills_finish_before_release_reap_and_reuse() {
        loom::model(|| {
            let registry = Arc::new(Registry::new());
            let slot = registry
                .claim(PROCESS_GROUP, &|group| panic!("unexpected kill of {group}"))
                .expect("a fresh registry has a free process-group slot");
            assert_eq!(slot, 0);
            let reused = Arc::new(AtomicBool::new(false));
            let sweeping = {
                let registry = Arc::clone(&registry);
                let reused = Arc::clone(&reused);
                loom::thread::spawn(move || {
                    let fatal = registry.interrupt(libc::SIGINT, &|group| {
                        assert_eq!(group, PROCESS_GROUP);
                        loom::thread::yield_now();
                        assert!(!reused.load(Ordering::SeqCst), "kill used an identity after release/reap/reuse");
                    });
                    assert_eq!(fatal, Some(libc::SIGINT));
                })
            };
            registry.release(slot, PROCESS_GROUP);
            reused.store(true, Ordering::SeqCst);
            sweeping.join().expect("a sweep worker panic indicates a violated model invariant");
        });
    }

    #[cfg(target_os = "linux")]
    pub fn extracted_cgroup_writes_finish_before_descriptor_close_and_reuse() {
        loom::model(|| {
            let registry = Arc::new(Registry::new());
            let slot = registry
                .claim_cgroup(17, &|descriptor| panic!("unexpected kill descriptor {descriptor}"))
                .expect("a fresh registry has a free cgroup slot");
            assert_eq!(slot, 0);
            // SeqCst orders only this model witness's observations. It neither publishes nor
            // protects descriptor state: registry release/quiescence must prevent late writes.
            let closed = Arc::new(AtomicBool::new(false));
            let sweeping = {
                let registry = Arc::clone(&registry);
                let closed = Arc::clone(&closed);
                loom::thread::spawn(move || {
                    let fatal = registry.interrupt_with(libc::SIGINT, &|group| panic!("unexpected kill of {group}"), &|descriptor| {
                        assert_eq!(descriptor, 17);
                        loom::thread::yield_now();
                        assert!(!closed.load(Ordering::SeqCst), "signal wrote through a closed or reused descriptor");
                    });
                    assert_eq!(fatal, Some(libc::SIGINT));
                })
            };
            registry.release_cgroup(slot, 17);
            closed.store(true, Ordering::SeqCst);
            sweeping.join().expect("a sweep worker panic indicates a violated model invariant");
        });
    }

    pub fn only_the_final_cleanup_owner_can_take_fatal_responsibility() {
        fn cleanup(registry: &Registry, groups_done: &AtomicBool, cgroups_done: &AtomicBool, closing: bool) -> Option<i32> {
            let kill = |group| {
                assert_eq!(group, PROCESS_GROUP);
                loom::thread::yield_now();
                groups_done.store(true, Ordering::SeqCst);
            };
            let kill_cgroup = |descriptor| {
                assert_eq!(descriptor, 17);
                loom::thread::yield_now();
                cgroups_done.store(true, Ordering::SeqCst);
            };
            let fatal = if closing {
                registry.close_with(&kill, &kill_cgroup)
            } else {
                registry.interrupt_with(libc::SIGINT, &kill, &kill_cgroup)
            };
            assert_eq!(
                fatal.filter(|_| !groups_done.load(Ordering::SeqCst) || !cgroups_done.load(Ordering::SeqCst)),
                None,
                "fatal responsibility preceded completion of group and cgroup cleanup"
            );
            fatal
        }

        for final_close in [false, true] {
            loom::model(move || {
                let registry = Arc::new(Registry::new());
                let slot = registry
                    .claim(PROCESS_GROUP, &|group| panic!("unexpected kill of {group}"))
                    .expect("a fresh registry has a free process-group slot");
                assert_eq!(slot, 0);
                registry.cgroups[0].store(18, Ordering::SeqCst);
                if final_close {
                    registry.open();
                }
                let groups_done = Arc::new(AtomicBool::new(false));
                let cgroups_done = Arc::new(AtomicBool::new(false));
                let sweeping = {
                    let registry = Arc::clone(&registry);
                    let groups_done = Arc::clone(&groups_done);
                    let cgroups_done = Arc::clone(&cgroups_done);
                    loom::thread::spawn(move || cleanup(&registry, &groups_done, &cgroups_done, false))
                };
                let main_fatal = cleanup(&registry, &groups_done, &cgroups_done, final_close);
                let worker_fatal = sweeping
                    .join()
                    .expect("a cleanup worker panic indicates a violated model invariant");
                let mut fatalities = 0;
                for signal in [main_fatal, worker_fatal].into_iter().flatten() {
                    assert_eq!(signal, libc::SIGINT);
                    fatalities += 1;
                }
                assert!(fatalities >= 1, "fatal responsibility was lost");
                if final_close {
                    assert_eq!(fatalities, 1, "only the final owner may accept deferred fatal responsibility");
                }
            });
        }
    }

    pub fn claim_versus_sweep_never_orphans_the_claimed_group() {
        loom::model(|| {
            let registry = Arc::new(Registry::new());

            let claiming = {
                let registry = Arc::clone(&registry);
                loom::thread::spawn(move || {
                    let killed = Cell::new(false);
                    let kill = |group| {
                        assert_eq!(group, PROCESS_GROUP);
                        killed.set(true);
                    };

                    assert_eq!(registry.claim(PROCESS_GROUP, &kill), Some(0));
                    killed.get()
                })
            };
            let killed_on_sweep = Cell::new(false);
            let kill = |group| {
                assert_eq!(group, PROCESS_GROUP);
                killed_on_sweep.set(true);
            };
            assert_eq!(registry.interrupt(libc::SIGINT, &kill), Some(libc::SIGINT));

            let killed_on_claim = claiming.join().expect("a claim worker panic indicates a violated model invariant");

            assert!(
                killed_on_claim || killed_on_sweep.get(),
                "the claimed group escaped both sides of the protocol"
            );
        });
    }

    /// The whole handshake — open, check, claim, close — against a handler racing every step.
    ///
    /// This is the model of the argument in this module's own documentation, and the one the
    /// threaded test beside it explicitly cannot make: that there is no interleaving in which the
    /// spawner believes the run is calm and the handler believes nothing is being spawned. Either
    /// the spawner reads the signal and creates nothing, or the group it created is killed — by its
    /// own registration, by the handler's sweep, or by the sweep the last window out performs.
    ///
    /// Fails as soon as either side's sequentially consistent operation or fence is weakened,
    /// because Dekker's argument is the only thing holding the two reads together.
    pub fn a_spawn_window_never_leaves_an_unwatched_child() {
        loom::model(|| {
            let registry = Arc::new(Registry::new());

            let handling = {
                let registry = Arc::clone(&registry);
                loom::thread::spawn(move || {
                    let killed = Cell::new(false);
                    let kill = |group| {
                        assert_eq!(group, PROCESS_GROUP);
                        killed.set(true);
                    };

                    (registry.interrupt(libc::SIGINT, &kill), killed.get())
                })
            };

            let killed_on_spawn = Cell::new(false);
            let kill = |group| {
                assert_eq!(group, PROCESS_GROUP);
                killed_on_spawn.set(true);
            };
            registry.open();
            let created = registry.signal() == super::CALM;
            if created {
                assert_eq!(registry.claim(PROCESS_GROUP, &kill), Some(0));
            }
            let spawn_fatal = registry.close(&kill);
            let (handler_fatal, killed_on_interrupt) = handling
                .join()
                .expect("a handler worker panic indicates a violated model invariant");
            assert!(
                matches!(
                    (spawn_fatal, handler_fatal),
                    (Some(libc::SIGINT), None | Some(libc::SIGINT)) | (None, Some(libc::SIGINT))
                ),
                "the signal must retain a re-raise owner"
            );

            assert!(
                !created || killed_on_spawn.get() || killed_on_interrupt,
                "a child created during an interrupt was left running by both sides"
            );
        });
    }

    /// However the two sides interleave, at least one accepts responsibility for re-raising.
    ///
    /// The other half of the same protocol, and the one a missing kill would not reveal. A handler
    /// that finds a window open defers re-raising the signal to the last spawner leaving the
    /// window. The model records that responsibility rather than process termination itself.
    pub fn a_terminal_signal_always_has_a_reraise_owner() {
        loom::model(|| {
            let registry = Arc::new(Registry::new());

            let handling = {
                let registry = Arc::clone(&registry);
                loom::thread::spawn(move || {
                    let kill = |group| assert_eq!(group, PROCESS_GROUP);

                    registry.interrupt(libc::SIGINT, &kill)
                })
            };

            let kill = |group| assert_eq!(group, PROCESS_GROUP);
            registry.open();
            if registry.signal() == super::CALM {
                assert_eq!(registry.claim(PROCESS_GROUP, &kill), Some(0));
            }
            let spawn_fatal = registry.close(&kill);
            let handler_fatal = handling
                .join()
                .expect("a handler worker panic indicates a violated model invariant");

            assert!(
                matches!(
                    (spawn_fatal, handler_fatal),
                    (Some(libc::SIGINT), None | Some(libc::SIGINT)) | (None, Some(libc::SIGINT))
                ),
                "neither side accepted responsibility for re-raising the terminal signal"
            );
        });
    }
}
