// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

pub async fn polled(asynchronous: bool) -> bool {
    ::gamma_rt::f(1u32);
    { if ::gamma_rt::a(1u32) { false } else { { asynchronous } } }
}

pub unsafe fn unchecked(unchecked: bool) -> bool {
    ::gamma_rt::f(2u32);
    { if ::gamma_rt::a(2u32) { false } else { { unchecked } } }
}

pub fn shared() -> &'static [usize] {
    ::gamma_rt::f(3u32);
    {
        if ::gamma_rt::a(3u32) {
            &[]
        } else {
            { (if ::gamma_rt::a(7u32) { &[(8), 9] } else { &[7, 9] }) }
        }
    }
}

pub fn exclusive(values: &mut [usize]) -> &mut [usize] {
    ::gamma_rt::f(4u32);
    {
        if ::gamma_rt::a(4u32) {
            values
        } else {
            { if values.len() > 1 { &mut values[1..] } else { values } }
        }
    }
}

pub struct Host;

impl Host {
    pub fn accepts(&self, accepted: bool) -> bool {
        ::gamma_rt::f(5u32);
        { if ::gamma_rt::a(5u32) { false } else { { accepted } } }
    }
}

pub trait Switch {
    fn enabled(&self) -> bool {
        ::gamma_rt::f(6u32);
        { if ::gamma_rt::a(6u32) { false } else { { true } } }
    }
}
