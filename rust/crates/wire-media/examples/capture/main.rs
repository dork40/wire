//! capture list
//! capture monitor <name> <fps> <seconds>
//! capture window <part of the title> <fps> <seconds>
//! capture portal monitor|window gpu|cpu <seconds>   opens the dialog of the desktop
//! capture node gpu|cpu <seconds> <node>   pictures that somebody else has asked PipeWire for
//! capture x11 monitor|<title> gpu|cpu <seconds>
//! capture share monitor|window <seconds>   the way of `/share`, with the GPU and then without
//! capture cancel   gives up while the desktop asks
//! capture camera <device> <seconds>          switches the webcam on for that time
//!   COLOURS=1 also decodes and prints the average colour. Costs CPU.
//!
//! Prints frame rate, CPU use and latency. Encoded frames are counted and thrown away.
//!
//! Linux only; `desktop` does a part of this everywhere.
#[cfg(target_os = "linux")]
mod linux;

fn main() {
    #[cfg(target_os = "linux")]
    linux::main();
}
