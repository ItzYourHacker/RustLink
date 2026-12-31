pub mod crossfade;
pub mod decode;
pub mod demux;
pub mod ducking;
pub mod fade;
pub mod filters;
pub mod flac_seek;
pub mod flow;
pub mod history;
pub mod input;
pub mod loudness;
pub mod mixer;
pub mod mpegts;
pub mod resource;
pub mod scratch;
pub mod silence;
pub mod tape;
pub mod volume;
pub mod webm_seek;

pub const RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;

#[cfg(test)]
mod demux_tests;
#[cfg(test)]
mod filter_tests;
#[cfg(test)]
mod flow_tests;
#[cfg(test)]
mod stage_tests;
