// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

macro_rules! __gamma_promoted0_select {
    () => {
        8
    };
}

pub async fn polled(asynchronous: bool) -> bool {
    ::gamma_rt::f(1u32);
    { if ::gamma_rt::a(1u32) { false } else { { asynchronous } } }
}

pub unsafe fn unchecked(unchecked: bool) -> bool {
    ::gamma_rt::f(2u32);
    { if ::gamma_rt::a(2u32) { false } else { { unchecked } } }
}

pub fn shared() -> &'static [i32] {
    ::gamma_rt::f(3u32);
    {
        if ::gamma_rt::a(3u32) {
            &[]
        } else {
            {
                ({
                    macro_rules! __gamma_promoted1_314 {
                        ($select:ident) => {
                            &$select!((315, 321), [$select!((316, 317), 7), $select!((319, 320), 9)])
                        };
                    }
                    (if ::gamma_rt::a(7u32) {
                        {
                            macro_rules! __gamma_promoted1_select {
                                ((316, 317), $_original:expr) => {
                                    (__gamma_promoted0_select!())
                                };
                                ($_site:tt, $original:expr) => {
                                    $original
                                };
                            }
                            __gamma_promoted1_314!(__gamma_promoted1_select)
                        }
                    } else {
                        (if ::gamma_rt::a(8u32) {
                            {
                                macro_rules! __gamma_promoted1_select {
                                    ((319, 320), $_original:expr) => {
                                        (10)
                                    };
                                    ($_site:tt, $original:expr) => {
                                        $original
                                    };
                                }
                                __gamma_promoted1_314!(__gamma_promoted1_select)
                            }
                        } else {
                            (if ::gamma_rt::a(9u32) {
                                &[11, 12]
                            } else {
                                (if ::gamma_rt::a(10u32) {
                                    {
                                        macro_rules! __gamma_promoted1_select {
                                            ((315, 321), $_original:expr) => {
                                                ([13, 14])
                                            };
                                            ($_site:tt, $original:expr) => {
                                                $original
                                            };
                                        }
                                        __gamma_promoted1_314!(__gamma_promoted1_select)
                                    }
                                } else {
                                    &[7, 9]
                                })
                            })
                        })
                    })
                }) as &[i32]
            }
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
