//! Sysfs-driven RTC wakeup and suspend-to-RAM (delegated to `kindle-hw`).

pub(crate) use kindle_hw::power::{arm_wakealarm, find_wakealarm, suspend_to_mem};
