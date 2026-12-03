// edition:2024
// The probe finds `std::time::Duration` by `clippy_utils::sym::Duration`, one of
// the extra symbols that only a driver built for this nightly has. A driver
// without them reports nothing here (or fails), and this test fails.
#![warn(evorch_driver_probe)]

mod mine {
    pub struct Duration;
}

fn main() {
    let _d = std::time::Duration::from_millis(1);
    let _m = mine::Duration;
}
