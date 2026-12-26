// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

pub mod fprintd;
pub mod greeter;
pub mod locker;

mod wayland;

mod common;

mod keyboard_layout_wayland;

mod localize;

#[cfg(feature = "logind")]
mod logind;

#[cfg(feature = "networkmanager")]
mod networkmanager;

mod platform;

#[cfg(feature = "upower")]
mod upower;

mod time;
