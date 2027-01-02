use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use machina_hw_core::clock::ClockSource;

#[test]
fn test_clock_source_advance() {
    let clock = ClockSource::new();
    assert_eq!(clock.now_ns(), 0);
    clock.advance_ns(1_000_000);
    assert_eq!(clock.now_ns(), 1_000_000);
}

#[test]
fn test_clock_source_timer_expiry() {
    let clock = ClockSource::new();
    let fired = Arc::new(AtomicBool::new(false));
    let fired_clone = fired.clone();
    clock.schedule_ns(500_000, move || {
        fired_clone.store(true, Ordering::SeqCst);
    });
    clock.advance_ns(499_999);
    assert!(!fired.load(Ordering::SeqCst));
    clock.advance_ns(1);
    assert!(fired.load(Ordering::SeqCst));
}

#[test]
fn test_clock_source_timer_cancel() {
    let clock = ClockSource::new();
    let fired = Arc::new(AtomicBool::new(false));
    let fired_clone = fired.clone();
    let token = clock.schedule_ns(100, move || {
        fired_clone.store(true, Ordering::SeqCst);
    });
    assert!(clock.cancel(&token));
    clock.advance_ns(200);
    assert!(!fired.load(Ordering::SeqCst));
}

#[test]
fn test_clock_source_multiple_timers_order() {
    let clock = ClockSource::new();
    let order = Arc::new(std::sync::Mutex::new(Vec::new()));
    let o1 = order.clone();
    let o2 = order.clone();
    let o3 = order.clone();
    clock.schedule_ns(300, move || o3.lock().unwrap().push(3));
    clock.schedule_ns(100, move || o1.lock().unwrap().push(1));
    clock.schedule_ns(200, move || o2.lock().unwrap().push(2));
    clock.advance_ns(300);
    assert_eq!(*order.lock().unwrap(), vec![1, 2, 3]);
}
