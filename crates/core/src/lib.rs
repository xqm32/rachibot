//! Pure zero-I/O domain core for `rachibot`.

pub mod dsl;
pub mod error;
pub mod html;
pub mod i18n;
pub mod media;
pub mod str_ext;
pub mod time;
pub mod types;
pub mod ui;

pub use dsl::SessionKey;
pub use error::{DomainError, ErrorKind, ErrorSpec, Result};
pub use i18n::Locale;
pub use types::{
    ActionButton, CatalogEntry, ImageFile, ImageOptions, MAX_HISTORY_TEXT_BYTES, Message, Part,
    Reply, Request, Role, Surface, Target, TurnEvent, Usage,
};
