//! Load and validate the four-file context pack.
//!
//! [`SoulDir`] names the directory that holds `soul.md`, `user.md`,
//! `rules.md`, and `glossary.md`. When no flag or `SOFTWAKE_SOUL_DIR` is set,
//! that directory is `$XDG_CONFIG_HOME/softwake/soul` (or
//! `$HOME/.config/softwake/soul`). [`load`] and [`try_load`] read those files
//! into a [`SoulPack`]. [`SoulPack::render_instructions`] builds the system
//! prompt for an awake session: identity, user profile, rules, glossary, and a
//! code-owned runtime policy block.
//!
//! This crate does not open a socket, a microphone, or a model client.

mod error;
mod glossary;
mod load;
mod paths;

pub use error::{SoulError, SoulFile};
pub use glossary::{
    ConfirmEcho, EchoReply, EchoReplyError, Glossary, GlossaryError, classify_echo_reply,
};
pub use load::{DEFAULT_AGENT_NAME, MAX_FILE_BYTES, SoulPack, SoulStatus, load, try_load};
pub use paths::{SoulDir, SoulPaths, resolve_config_dir, resolve_soul_dir, resolve_soul_dir_from};
