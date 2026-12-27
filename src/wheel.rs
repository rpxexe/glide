//! Injects scrolling evenly.
//!
//! A touchpad sends a hundred or more tiny scroll steps a second, and a network delivers them in
//! bursts. Injected as they come, a burst is a jump, and the many injections hold up the thread
//! that serves the mouse hook. So amounts are added up here and injected once per frame.

use crate::input;
use std::sync::{Condvar, Mutex, Once};
use std::time::Duration;

/// About one frame: Windows rounds it up to its timer, 16 ms.
const FRAME: Duration = Duration::from_millis(10);
const NOTCH: i32 = 120;

/// Not injected yet: vertical and horizontal.
static PENDING: Mutex<[i32; 2]> = Mutex::new([0; 2]);
static MORE: Condvar = Condvar::new();

/// Takes this frame's share. A normal amount goes at once; a pile is spread over a few frames.
fn share(pending: &mut i32) -> i32 {
    let step = if pending.abs() <= NOTCH { *pending } else { pending.signum() * (pending.abs() / 3).max(NOTCH) };
    *pending -= step;
    step
}

pub fn scroll(delta: i32, horizontal: bool) {
    static START: Once = Once::new();
    START.call_once(|| {
        std::thread::spawn(run);
    });
    let mut pending = PENDING.lock().unwrap();
    let slot = &mut pending[horizontal as usize];
    // Turning round takes effect immediately instead of first finishing the old direction.
    *slot = if slot.signum() == -delta.signum() { delta } else { slot.saturating_add(delta) };
    MORE.notify_one();
}

/// Injects the rest now, so that a key or click that follows stays after it.
pub fn flush() {
    let rest = std::mem::take(&mut *PENDING.lock().unwrap());
    inject(rest);
}

fn inject(amounts: [i32; 2]) {
    for (axis, delta) in amounts.into_iter().enumerate().filter(|(_, d)| *d != 0) {
        input::send_wheel(delta, axis == 1);
    }
}

fn run() {
    loop {
        let mut pending = MORE.wait_while(PENDING.lock().unwrap(), |p| *p == [0; 2]).unwrap();
        let now = [share(&mut pending[0]), share(&mut pending[1])];
        // Not while locked: injecting waits for the mouse hooks.
        drop(pending);
        inject(now);
        std::thread::sleep(FRAME);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bursts_are_spread_and_nothing_is_lost() {
        for total in [1, -7, 120, 1000, -5000] {
            let (mut pending, mut steps) = (total, Vec::new());
            while pending != 0 {
                steps.push(share(&mut pending));
            }
            assert_eq!(steps.iter().sum::<i32>(), total);
            assert!(steps.len() <= 12 && steps.iter().all(|s| s.signum() == total.signum()));
        }
        assert_eq!(share(&mut 5), 5);
    }
}
