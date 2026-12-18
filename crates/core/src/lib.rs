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
    ActionButton, CatalogEntry, FilePart, ImageFile, ImageOptions, InlineFilePart,
    MAX_HISTORY_TEXT_BYTES, Message, Part, Reply, Request, Role, Surface, Target, TextFormat,
    TurnEvent, Usage,
};

/// Deserializes a field whose JSON value may be omitted or explicitly `null`, falling back to `T::default()`.
pub fn deserialize_null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    T: Default + serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    <Option<T> as serde::Deserialize>::deserialize(deserializer).map(Option::unwrap_or_default)
}

/// Declares a serde `Deserialize + Default` DTO struct with `#[serde(default)]` and automatic
/// `deserialize_null_default` on every field.
#[macro_export]
macro_rules! json_struct {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident {
            $(
                $(#[$fmeta:meta])*
                $fvis:vis $field:ident : $ty:ty
            ),* $(,)?
        }
    ) => {
        #[derive(::serde::Deserialize, Default)]
        #[serde(default)]
        $(#[$meta])*
        $vis struct $name {
            $(
                $(#[$fmeta])*
                #[serde(deserialize_with = "rb_core::deserialize_null_default")]
                $fvis $field: $ty,
            )*
        }
    };
}
