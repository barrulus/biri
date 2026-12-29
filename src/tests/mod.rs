use fixture::Fixture;

mod client;
mod fixture;
mod server;
mod test_input_backend;

mod animations;
mod binds;
mod carousel;
#[cfg(any(feature = "xdp-gnome-screencast", feature = "xdp-gnome-remote-desktop"))]
mod dbus;
mod floating;
mod fullscreen;
#[cfg(feature = "xdp-gnome-remote-desktop")]
mod input_capture;
mod keyboard_config;
mod layer_shell;
mod pointer_warping;
mod remove_output;
mod shaders;
mod transactions;
mod virtual_output;
mod virtual_pointer;
mod window_opening;
