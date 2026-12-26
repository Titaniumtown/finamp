//! On the machine's own sound device, with nothing to hear. Not run with the
//! rest: `cargo test --test real_output -- --ignored`, and watch the system's
//! list of streams meanwhile.
#![cfg(feature = "device")]

use rustyamp::device::DeviceOutput;
use rustyamp::player::{Player, PlayerOptions};
use std::time::Duration;

#[test]
#[ignore = "needs a sound device"]
fn an_idle_player_lets_go_of_the_device() {
    let player = Player::new(Box::new(DeviceOutput::open_default().expect("a device")), PlayerOptions::default()).expect("starts");
    std::thread::sleep(Duration::from_secs(9));
    drop(player);
}
