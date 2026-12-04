use std::fmt::Display;
use twilight_util::builder::embed::EmbedBuilder;

pub const SUCCESS_COLOR: u32 = 0x43A047;
pub const FAILURE_COLOR: u32 = 0xE53935;
pub const INFO_COLOR: u32 = 0x673AB7;

pub fn success() -> EmbedBuilder {
    EmbedBuilder::new().title("Success").color(SUCCESS_COLOR)
}

pub fn failure(error: impl Display) -> EmbedBuilder {
    EmbedBuilder::new()
        .title("Failure")
        .color(FAILURE_COLOR)
        .description(format!("```\n{error}\n```"))
}

pub fn info() -> EmbedBuilder {
    EmbedBuilder::new().color(INFO_COLOR)
}
