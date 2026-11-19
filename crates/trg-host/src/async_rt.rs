use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use crate::control::{ConcurrencyGate, GatePermit, YieldToken};
use crate::qos::{PriorityClass, QosGuard};

/// Future that resolves as soon as its [`YieldToken`] triggers (focus, preemption, or memory cliff).
#[derive(Debug)]
pub struct YieldFuture {
    token: YieldToken,
}

impl YieldFuture {
    pub(crate) fn new(token: YieldToken) -> Self {
        Self { token }
    }
}

impl Future for YieldFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.token.should_yield() {
            return Poll::Ready(());
        }
        self.token.register_waker(cx.waker());
        if self.token.should_yield() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

/// Non-blocking permit acquisition future for [`ConcurrencyGate`].
#[derive(Debug)]
pub struct AcquireFuture {
    gate: Arc<ConcurrencyGate>,
}

impl AcquireFuture {
    pub(crate) fn new(gate: Arc<ConcurrencyGate>) -> Self {
        Self { gate }
    }
}

impl Future for AcquireFuture {
    type Output = GatePermit;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Some(permit) = self.gate.try_acquire() {
            return Poll::Ready(permit);
        }
        self.gate.register_waker(cx.waker());
        match self.gate.try_acquire() {
            Some(permit) => Poll::Ready(permit),
            None => Poll::Pending,
        }
    }
}

/// Poll-scoped OS QoS wrapper safe across async work-stealing thread migrations.
#[derive(Debug)]
pub struct QosFuture<F> {
    class: PriorityClass,
    inner: F,
}

/// Wrap `future` so each `poll()` runs under `class` and restores the worker thread's QoS on return.
pub fn with_qos<F: Future>(class: PriorityClass, future: F) -> QosFuture<F> {
    QosFuture {
        class,
        inner: future,
    }
}

impl<F: Future> Future for QosFuture<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let class = self.class;
        // Safety: we never move `inner` out of `self`; projection preserves pinning.
        let inner = unsafe { self.map_unchecked_mut(|s| &mut s.inner) };
        let _qos = QosGuard::enter(class);
        inner.poll(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Wake, Waker};

    use super::*;
    use crate::qos::current_thread_qos;
    use crate::{Host, Task};

    struct CountWake(AtomicUsize);
    impl Wake for CountWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn test_waker() -> (Arc<CountWake>, Waker) {
        let cw = Arc::new(CountWake(AtomicUsize::new(0)));
        let w = Waker::from(Arc::clone(&cw));
        (cw, w)
    }

    #[test]
    fn async_yield_gate_and_poll_scoped_qos_work_without_blocking() {
        let host = Host::fast([]);
        let tok = host.yield_token();
        let mut yf = Box::pin(tok.yielded());
        let (cw, waker) = test_waker();
        let mut cx = Context::from_waker(&waker);

        assert!(matches!(yf.as_mut().poll(&mut cx), Poll::Pending));
        let focus = host.enter_focus();
        assert!(cw.0.load(Ordering::Relaxed) >= 1);
        assert!(matches!(yf.as_mut().poll(&mut cx), Poll::Ready(())));
        drop(focus);

        // Non-blocking ConcurrencyGate::acquire_async wakes when permit drops or limit rises.
        let gate = ConcurrencyGate::new(1);
        let held = gate.acquire();
        let mut af = Box::pin(gate.acquire_async());
        let (cw2, waker2) = test_waker();
        let mut cx2 = Context::from_waker(&waker2);
        assert!(matches!(af.as_mut().poll(&mut cx2), Poll::Pending));
        drop(held);
        assert!(cw2.0.load(Ordering::Relaxed) >= 1);
        assert!(matches!(af.as_mut().poll(&mut cx2), Poll::Ready(_)));

        // Poll-scoped QosFuture applies QoS during poll and restores on return.
        assert_eq!(current_thread_qos(), PriorityClass::Normal);
        let mut qf = Box::pin(with_qos(PriorityClass::Efficient, async {
            current_thread_qos()
        }));
        match qf.as_mut().poll(&mut cx) {
            Poll::Ready(inside) => assert_eq!(inside, PriorityClass::Efficient),
            Poll::Pending => panic!("expected immediate ready"),
        }
        assert_eq!(current_thread_qos(), PriorityClass::Normal);

        // Host::run_async runs future and folds span telemetry cleanly.
        let mut rf = Box::pin(host.run_async(
            Task::background("async_bg", "poll_op", 10).qos(PriorityClass::Efficient),
            |ctx| async move { (ctx.qos, current_thread_qos()) },
        ));
        match rf.as_mut().poll(&mut cx) {
            Poll::Ready((chosen, active)) => {
                assert_eq!(chosen, PriorityClass::Efficient);
                assert_eq!(active, PriorityClass::Efficient);
            }
            Poll::Pending => panic!("expected ready"),
        }
        assert_eq!(current_thread_qos(), PriorityClass::Normal);
    }
}
