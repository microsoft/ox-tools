// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

macro_rules! __gamma_promoted0_select {
    () => { 8 };
}

pub async fn polled(asynchronous: bool) -> bool {
    asynchronous
}

pub unsafe fn unchecked(unchecked: bool) -> bool {
    unchecked
}

pub fn shared() -> &'static [i32] {
    &[7, 9] as &[i32]
}

pub fn exclusive(values: &mut [usize]) -> &mut [usize] {
    if values.len() > 1 { &mut values[1..] } else { values }
}

pub struct Host;

impl Host {
    pub fn accepts(&self, accepted: bool) -> bool {
        accepted
    }
}

pub trait Switch {
    fn enabled(&self) -> bool {
        true
    }
}
