//! Zero-copy in-place future polling slots:
//! - [`InlineSlot`]: stack-pinned reusable slot for `serial` and empty-waterfall terminals.
//! - [`ReusableSlot`] / [`SlotFuture`]: heap-reusable fixed-address slot for `parallel` and `emit`.
//! - [`SlotSlab`] / [`SlabHandle`]: per-chain chunked arena for `waterfall`, avoiding per-hop `Box::pin`.

use std::any::Any;
use std::future::Future;
use std::marker::{PhantomData, PhantomPinned};
use std::mem::{align_of, size_of, MaybeUninit};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::Pin;
use std::ptr;
use std::task::{Context, Poll};

pub(crate) use super::slot_slab::{SlabHandle, SlabPoll, SlotSlab};

const INLINE_BYTES: usize = 256;
const INLINE_ALIGN: usize = 16;

#[repr(C, align(16))]
pub(super) struct AlignedBuf([MaybeUninit<u8>; INLINE_BYTES]);

impl AlignedBuf {
    #[inline]
    pub(super) fn uninit() -> Self {
        Self([MaybeUninit::uninit(); INLINE_BYTES])
    }
}

pub(crate) struct InlineVtable<T> {
    pub(super) poll: unsafe fn(*mut u8, &mut Context<'_>) -> Poll<T>,
    pub(super) drop: unsafe fn(*mut u8),
}

pub(super) struct VtableOf<F>(PhantomData<F>);

impl<F: Future> VtableOf<F> {
    pub(super) const VTABLE: InlineVtable<F::Output> = InlineVtable {
        poll: |ptr, cx| {
            // SAFETY: `ptr` points to a live, pinned `F` stored in `AlignedBuf`.
            unsafe { Pin::new_unchecked(&mut *(ptr as *mut F)).poll(cx) }
        },
        drop: |ptr| {
            // SAFETY: `ptr` points to an initialized `F` that will not be used again.
            unsafe { ptr::drop_in_place(ptr as *mut F) }
        },
    };
}

/// Drops `*mut T` in place when dropped (including during unwind).
struct DropInPlace<T>(*mut T);

impl<T> Drop for DropInPlace<T> {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: constructed immediately after `ptr::write(self.0, value)` and
        // forgotten only when ownership transfers to a live slot state.
        unsafe { ptr::drop_in_place(self.0) };
    }
}

#[inline]
pub(super) fn fits_inline<T>() -> bool {
    size_of::<T>() <= INLINE_BYTES && align_of::<T>() <= INLINE_ALIGN
}

/// Write `fut` at pinned `ptr` and poll it once statically. On `Ready`, drops
/// `fut` in place before returning; on `Pending`, leaves `fut` live at `ptr`.
#[inline]
pub(super) unsafe fn poll_at<F: Future>(
    ptr: *mut F,
    cx: &mut Context<'_>,
    fut: F,
) -> Poll<F::Output> {
    // SAFETY: caller guarantees `ptr` is aligned, pinned, and uninitialized for `F`.
    unsafe { ptr::write(ptr, fut) };
    let guard = DropInPlace(ptr);
    // SAFETY: `ptr` lives at a fixed pinned address.
    match unsafe { Pin::new_unchecked(&mut *ptr).poll(cx) } {
        Poll::Ready(out) => {
            drop(guard);
            Poll::Ready(out)
        }
        Poll::Pending => {
            std::mem::forget(guard);
            Poll::Pending
        }
    }
}

/// Build a future with `make`, write `wrap(fut)` at pinned `ptr`, and poll
/// `project(&mut *ptr)` once inside a single `catch_unwind`. On `Pending`,
/// leaves `Wrap` initialized at `ptr` for subsequent `Wrap::poll` calls.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn poll_catching_at<F, Wrap, T, Make, Map, OnPanic>(
    ptr: *mut Wrap,
    cx: &mut Context<'_>,
    make: Make,
    wrap: fn(F) -> Wrap,
    project: fn(&mut Wrap) -> &mut F,
    map_ready: Map,
    on_panic: OnPanic,
) -> Poll<T>
where
    F: Future,
    Wrap: Future<Output = T>,
    Make: FnOnce() -> F,
    Map: FnOnce(F::Output) -> T,
    OnPanic: FnOnce(Box<dyn Any + Send>) -> T,
{
    let polled = catch_unwind(AssertUnwindSafe(|| {
        let fut = make();
        // SAFETY: caller guarantees `ptr` is aligned, pinned, and uninitialized for `Wrap`.
        unsafe { ptr::write(ptr, wrap(fut)) };
        let guard = DropInPlace(ptr);
        // SAFETY: `ptr` is pinned; `project` structurally pins `F`.
        match unsafe { Pin::new_unchecked(project(&mut *ptr)).poll(cx) } {
            Poll::Ready(out) => {
                drop(guard);
                Poll::Ready(out)
            }
            Poll::Pending => {
                std::mem::forget(guard);
                Poll::Pending
            }
        }
    }));
    match polled {
        Ok(Poll::Ready(out)) => Poll::Ready(map_ready(out)),
        Ok(Poll::Pending) => Poll::Pending,
        Err(panic) => Poll::Ready(on_panic(panic)),
    }
}

/// Boxed fallback for futures larger than `INLINE_BYTES` or over-aligned.
#[inline]
pub(super) fn poll_catching_boxed<'a, F, Wrap, T, Make, OnPanic>(
    cx: &mut Context<'_>,
    make: Make,
    wrap: fn(F) -> Wrap,
    on_panic: OnPanic,
) -> Result<T, Pin<Box<dyn Future<Output = T> + Send + 'a>>>
where
    F: Future + Send + 'a,
    Wrap: Future<Output = T> + Send + 'a,
    Make: FnOnce() -> F,
    OnPanic: FnOnce(Box<dyn Any + Send>) -> T,
{
    let mut boxed = match catch_unwind(AssertUnwindSafe(|| Box::pin(wrap(make())))) {
        Ok(boxed) => boxed,
        Err(panic) => return Ok(on_panic(panic)),
    };
    match boxed.as_mut().poll(cx) {
        Poll::Ready(out) => Ok(out),
        Poll::Pending => Err(boxed),
    }
}

// ── InlineSlot (stack-pinned, reused across serial listeners) ────────────────

enum InlineSlotState<'a, T: 'static> {
    Empty,
    Inline(&'static InlineVtable<T>),
    Boxed(Pin<Box<dyn Future<Output = T> + Send + 'a>>),
}

/// Stack-pinned reusable slot that writes a future directly to its final
/// pinned address and polls it once statically without returning a large struct.
pub(crate) struct InlineSlot<'a, T: 'static> {
    buf: AlignedBuf,
    state: InlineSlotState<'a, T>,
    _pinned: PhantomPinned,
}

// SAFETY: only stores `F: Future<Output = T> + Send + 'a`.
unsafe impl<'a, T: Send + 'static> Send for InlineSlot<'a, T> {}

impl<'a, T: Send + 'static> InlineSlot<'a, T> {
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            buf: AlignedBuf::uninit(),
            state: InlineSlotState::Empty,
            _pinned: PhantomPinned,
        }
    }

    #[inline]
    pub(crate) fn start<F>(mut self: Pin<&mut Self>, cx: &mut Context<'_>, fut: F) -> Poll<T>
    where
        F: Future<Output = T> + Send + 'a,
    {
        debug_assert!(
            matches!(self.state, InlineSlotState::Empty),
            "InlineSlot::start called while slot is occupied"
        );
        if fits_inline::<F>() {
            let ptr = unsafe { self.as_mut().get_unchecked_mut().buf.0.as_mut_ptr() as *mut F };
            match unsafe { poll_at(ptr, cx, fut) } {
                Poll::Ready(out) => Poll::Ready(out),
                Poll::Pending => {
                    unsafe {
                        self.get_unchecked_mut().state =
                            InlineSlotState::Inline(&VtableOf::<F>::VTABLE);
                    }
                    Poll::Pending
                }
            }
        } else {
            let mut boxed = Box::pin(fut);
            match boxed.as_mut().poll(cx) {
                Poll::Ready(out) => Poll::Ready(out),
                Poll::Pending => {
                    unsafe {
                        self.get_unchecked_mut().state = InlineSlotState::Boxed(boxed);
                    }
                    Poll::Pending
                }
            }
        }
    }

    #[inline]
    pub(crate) fn start_catching<F, Wrap, Make, Map, OnPanic>(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        make: Make,
        wrap: fn(F) -> Wrap,
        project: fn(&mut Wrap) -> &mut F,
        map_ready: Map,
        on_panic: OnPanic,
    ) -> Poll<T>
    where
        F: Future + Send + 'a,
        Wrap: Future<Output = T> + Send + 'a,
        Make: FnOnce() -> F,
        Map: FnOnce(F::Output) -> T,
        OnPanic: FnOnce(Box<dyn Any + Send>) -> T,
    {
        debug_assert!(
            matches!(self.state, InlineSlotState::Empty),
            "InlineSlot::start_catching called while slot is occupied"
        );
        if fits_inline::<Wrap>() {
            let ptr = unsafe { self.as_mut().get_unchecked_mut().buf.0.as_mut_ptr() as *mut Wrap };
            match unsafe { poll_catching_at(ptr, cx, make, wrap, project, map_ready, on_panic) } {
                Poll::Ready(out) => Poll::Ready(out),
                Poll::Pending => {
                    unsafe {
                        self.get_unchecked_mut().state =
                            InlineSlotState::Inline(&VtableOf::<Wrap>::VTABLE);
                    }
                    Poll::Pending
                }
            }
        } else {
            match poll_catching_boxed(cx, make, wrap, on_panic) {
                Ok(out) => Poll::Ready(out),
                Err(boxed) => {
                    unsafe {
                        self.get_unchecked_mut().state = InlineSlotState::Boxed(boxed);
                    }
                    Poll::Pending
                }
            }
        }
    }

    #[inline]
    pub(crate) fn poll_existing(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let this = unsafe { self.get_unchecked_mut() };
        match &mut this.state {
            InlineSlotState::Empty => unreachable!("poll_existing called on empty InlineSlot"),
            InlineSlotState::Inline(vtable) => {
                let vtable = *vtable;
                let ptr = this.buf.0.as_mut_ptr() as *mut u8;
                let poll = unsafe { (vtable.poll)(ptr, cx) };
                if poll.is_ready() {
                    this.state = InlineSlotState::Empty;
                    unsafe { (vtable.drop)(ptr) };
                }
                poll
            }
            InlineSlotState::Boxed(fut) => {
                let poll = fut.as_mut().poll(cx);
                if poll.is_ready() {
                    this.state = InlineSlotState::Empty;
                }
                poll
            }
        }
    }
}

impl<T: 'static> Drop for InlineSlot<'_, T> {
    #[inline]
    fn drop(&mut self) {
        if let InlineSlotState::Inline(vtable) = self.state {
            self.state = InlineSlotState::Empty;
            unsafe { (vtable.drop)(self.buf.0.as_mut_ptr() as *mut u8) };
        }
    }
}

// ── ReusableSlot / SlotFuture (heap-reusable for parallel & emit) ────────────

#[derive(Default)]
pub(crate) struct ReusableSlot {
    buf: Option<Box<AlignedBuf>>,
}

// SAFETY: `ReusableSlot` holds only uninitialized heap bytes.
unsafe impl Send for ReusableSlot {}

pub(crate) enum SlotPoll<T: 'static> {
    Done(T),
    Pending(SlotFuture<T>),
}

impl ReusableSlot {
    #[inline]
    pub(crate) fn new() -> Self {
        Self { buf: None }
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn start<F, T>(&mut self, cx: &mut Context<'_>, fut: F) -> SlotPoll<T>
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        if fits_inline::<F>() {
            let buf = self
                .buf
                .get_or_insert_with(|| Box::new(AlignedBuf::uninit()));
            let ptr = buf.0.as_mut_ptr() as *mut F;
            match unsafe { poll_at(ptr, cx, fut) } {
                Poll::Ready(out) => SlotPoll::Done(out),
                Poll::Pending => SlotPoll::Pending(SlotFuture {
                    inner: SlotInner::Inline {
                        buf: self.buf.take().expect("just inserted"),
                        vtable: &VtableOf::<F>::VTABLE,
                        active: true,
                    },
                }),
            }
        } else {
            let mut boxed = Box::pin(fut);
            match boxed.as_mut().poll(cx) {
                Poll::Ready(out) => SlotPoll::Done(out),
                Poll::Pending => SlotPoll::Pending(SlotFuture {
                    inner: SlotInner::Boxed(boxed),
                }),
            }
        }
    }

    #[inline]
    pub(crate) fn start_catching<F, Wrap, T, Make, Map, OnPanic>(
        &mut self,
        cx: &mut Context<'_>,
        make: Make,
        wrap: fn(F) -> Wrap,
        project: fn(&mut Wrap) -> &mut F,
        map_ready: Map,
        on_panic: OnPanic,
    ) -> SlotPoll<T>
    where
        F: Future + Send + 'static,
        Wrap: Future<Output = T> + Send + 'static,
        T: Send + 'static,
        Make: FnOnce() -> F,
        Map: FnOnce(F::Output) -> T,
        OnPanic: FnOnce(Box<dyn Any + Send>) -> T,
    {
        if fits_inline::<Wrap>() {
            let buf = self
                .buf
                .get_or_insert_with(|| Box::new(AlignedBuf::uninit()));
            let ptr = buf.0.as_mut_ptr() as *mut Wrap;
            match unsafe { poll_catching_at(ptr, cx, make, wrap, project, map_ready, on_panic) } {
                Poll::Ready(out) => SlotPoll::Done(out),
                Poll::Pending => SlotPoll::Pending(SlotFuture {
                    inner: SlotInner::Inline {
                        buf: self.buf.take().expect("just inserted"),
                        vtable: &VtableOf::<Wrap>::VTABLE,
                        active: true,
                    },
                }),
            }
        } else {
            match poll_catching_boxed(cx, make, wrap, on_panic) {
                Ok(out) => SlotPoll::Done(out),
                Err(boxed) => SlotPoll::Pending(SlotFuture {
                    inner: SlotInner::Boxed(boxed),
                }),
            }
        }
    }
}

enum SlotInner<T: 'static> {
    Inline {
        buf: Box<AlignedBuf>,
        vtable: &'static InlineVtable<T>,
        active: bool,
    },
    Boxed(Pin<Box<dyn Future<Output = T> + Send + 'static>>),
}

pub(crate) struct SlotFuture<T: 'static> {
    inner: SlotInner<T>,
}

// SAFETY: only constructed from `F: Future<Output = T> + Send + 'static`.
unsafe impl<T: Send + 'static> Send for SlotFuture<T> {}
impl<T: 'static> Unpin for SlotFuture<T> {}

impl<T: 'static> Future for SlotFuture<T> {
    type Output = T;

    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match &mut self.get_mut().inner {
            SlotInner::Inline {
                buf,
                vtable,
                active,
            } => {
                debug_assert!(*active, "SlotFuture polled after completion");
                let ptr = buf.0.as_mut_ptr() as *mut u8;
                let poll = unsafe { (vtable.poll)(ptr, cx) };
                if poll.is_ready() {
                    *active = false;
                    unsafe { (vtable.drop)(ptr) };
                }
                poll
            }
            SlotInner::Boxed(fut) => fut.as_mut().poll(cx),
        }
    }
}

impl<T: 'static> Drop for SlotFuture<T> {
    #[inline]
    fn drop(&mut self) {
        if let SlotInner::Inline {
            buf,
            vtable,
            active,
        } = &mut self.inner
        {
            if *active {
                *active = false;
                unsafe { (vtable.drop)(buf.0.as_mut_ptr() as *mut u8) };
            }
        }
    }
}
