//! Chunked fixed-address future slot slab owned by waterfall [`super::run::Chain`].
//! Slot `0` lives inline inside `Chain` (zero extra allocation for 1-listener
//! waterfalls); slots `>= 1` allocate lazily in 16-slot chunks whose heap
//! addresses never move for the lifetime of `Chain`.

use std::any::Any;
use std::cell::UnsafeCell;
use std::future::Future;
use std::pin::Pin;
#[cfg(debug_assertions)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::task::{Context, Poll};

use super::inline_future::{
    fits_inline, poll_at, poll_catching_at, poll_catching_boxed, AlignedBuf, InlineVtable, VtableOf,
};

const SLAB_CHUNK: usize = 16;

pub(crate) struct SlotSlab {
    first: UnsafeCell<AlignedBuf>,
    chunks: Box<[OnceLock<Box<[UnsafeCell<AlignedBuf>]>>]>,
    len: usize,
    #[cfg(debug_assertions)]
    used: Box<[AtomicBool]>,
}

// SAFETY: `start_at*` requires exclusive per-index access and `F: Send + 'static`.
unsafe impl Send for SlotSlab {}
unsafe impl Sync for SlotSlab {}

pub(crate) enum SlabPoll<T: 'static> {
    Done(T),
    Pending(SlabHandle<T>),
}

pub(crate) enum SlabHandle<T: 'static> {
    Inline {
        ptr: *mut u8,
        vtable: &'static InlineVtable<T>,
        active: bool,
    },
    Boxed(Pin<Box<dyn Future<Output = T> + Send + 'static>>),
}

unsafe impl<T: Send + 'static> Send for SlabHandle<T> {}
impl<T: 'static> Unpin for SlabHandle<T> {}

impl<T: 'static> SlabHandle<T> {
    #[inline]
    pub(crate) fn poll_in_place(&mut self, cx: &mut Context<'_>) -> Poll<T> {
        match self {
            Self::Inline {
                ptr,
                vtable,
                active,
            } => {
                debug_assert!(*active);
                let poll = unsafe { (vtable.poll)(*ptr, cx) };
                if poll.is_ready() {
                    *active = false;
                    unsafe { (vtable.drop)(*ptr) };
                }
                poll
            }
            Self::Boxed(fut) => fut.as_mut().poll(cx),
        }
    }
}

impl<T: 'static> Drop for SlabHandle<T> {
    #[inline]
    fn drop(&mut self) {
        if let Self::Inline {
            ptr,
            vtable,
            active,
        } = self
        {
            if *active {
                *active = false;
                unsafe { (vtable.drop)(*ptr) };
            }
        }
    }
}

impl SlotSlab {
    pub(crate) fn new(len: usize) -> Self {
        let rest = len.saturating_sub(1);
        let chunk_count = rest.div_ceil(SLAB_CHUNK);
        let chunks: Box<[OnceLock<Box<[UnsafeCell<AlignedBuf>]>>]> = if chunk_count == 0 {
            Vec::new().into_boxed_slice()
        } else {
            (0..chunk_count).map(|_| OnceLock::new()).collect()
        };
        Self {
            first: UnsafeCell::new(AlignedBuf::uninit()),
            chunks,
            len,
            #[cfg(debug_assertions)]
            used: (0..len).map(|_| AtomicBool::new(false)).collect(),
        }
    }

    #[cfg(debug_assertions)]
    #[inline]
    fn mark_used(&self, index: usize) {
        debug_assert!(
            index < self.len,
            "SlotSlab index {index} out of bounds ({})",
            self.len
        );
        let already = self.used[index].swap(true, Ordering::AcqRel);
        debug_assert!(!already, "SlotSlab index {index} entered more than once");
    }

    #[inline]
    fn slot_ptr(&self, index: usize) -> *mut u8 {
        debug_assert!(index < self.len);
        if index == 0 {
            return self.first.get() as *mut u8;
        }
        let rest_idx = index - 1;
        let chunk_idx = rest_idx / SLAB_CHUNK;
        let offset = rest_idx % SLAB_CHUNK;
        let chunk = self.chunks[chunk_idx].get_or_init(|| {
            let start = 1 + chunk_idx * SLAB_CHUNK;
            let count = (self.len - start).min(SLAB_CHUNK);
            (0..count)
                .map(|_| UnsafeCell::new(AlignedBuf::uninit()))
                .collect()
        });
        chunk[offset].get() as *mut u8
    }

    #[inline]
    pub(crate) unsafe fn start_at<F, T>(
        &self,
        index: usize,
        cx: &mut Context<'_>,
        fut: F,
    ) -> SlabPoll<T>
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        #[cfg(debug_assertions)]
        self.mark_used(index);
        if fits_inline::<F>() {
            let ptr = self.slot_ptr(index) as *mut F;
            match unsafe { poll_at(ptr, cx, fut) } {
                Poll::Ready(out) => SlabPoll::Done(out),
                Poll::Pending => SlabPoll::Pending(SlabHandle::Inline {
                    ptr: ptr as *mut u8,
                    vtable: &VtableOf::<F>::VTABLE,
                    active: true,
                }),
            }
        } else {
            let mut boxed = Box::pin(fut);
            match boxed.as_mut().poll(cx) {
                Poll::Ready(out) => SlabPoll::Done(out),
                Poll::Pending => SlabPoll::Pending(SlabHandle::Boxed(boxed)),
            }
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(crate) unsafe fn start_at_catching<F, Wrap, T, Make, Map, OnPanic>(
        &self,
        index: usize,
        cx: &mut Context<'_>,
        make: Make,
        wrap: fn(F) -> Wrap,
        project: fn(&mut Wrap) -> &mut F,
        map_ready: Map,
        on_panic: OnPanic,
    ) -> SlabPoll<T>
    where
        F: Future + Send + 'static,
        Wrap: Future<Output = T> + Send + 'static,
        T: Send + 'static,
        Make: FnOnce() -> F,
        Map: FnOnce(F::Output) -> T,
        OnPanic: FnOnce(Box<dyn Any + Send>) -> T,
    {
        #[cfg(debug_assertions)]
        self.mark_used(index);
        if fits_inline::<Wrap>() {
            let ptr = self.slot_ptr(index) as *mut Wrap;
            match unsafe { poll_catching_at(ptr, cx, make, wrap, project, map_ready, on_panic) } {
                Poll::Ready(out) => SlabPoll::Done(out),
                Poll::Pending => SlabPoll::Pending(SlabHandle::Inline {
                    ptr: ptr as *mut u8,
                    vtable: &VtableOf::<Wrap>::VTABLE,
                    active: true,
                }),
            }
        } else {
            match poll_catching_boxed(cx, make, wrap, on_panic) {
                Ok(out) => SlabPoll::Done(out),
                Err(boxed) => SlabPoll::Pending(SlabHandle::Boxed(boxed)),
            }
        }
    }
}
