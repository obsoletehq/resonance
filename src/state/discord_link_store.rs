#[derive(Clone, Debug, PartialEq)]
pub struct DiscordConnection {
    pub username: String,
}

#[derive(Default)]
pub struct DiscordLink {
    pub connection: Option<DiscordConnection>,
    pub badges: Vec<String>,
}

global_store!(DiscordLink);
