// SPDX-License-Identifier: MIT

//! Localization support backed by the embedded `i18n/` Fluent bundles.

use std::sync::LazyLock;

use i18n_embed::{
    fluent::{fluent_language_loader, FluentLanguageLoader},
    unic_langid::LanguageIdentifier,
    DefaultLocalizer, LanguageLoader, Localizer,
};
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "i18n/"]
struct Localizations;

/// The loader `fl!` reads from. Starts on the fallback language until [`init`] runs.
pub static LANGUAGE_LOADER: LazyLock<FluentLanguageLoader> = LazyLock::new(|| {
    let loader: FluentLanguageLoader = fluent_language_loader!();
    loader
        .load_fallback_language(&Localizations)
        .expect("embedded fallback translations must load");
    // Fluent wraps every placeable in invisible U+2068/U+2069 isolation marks.
    // They end up in the widget text, skewing measurements and exact matches,
    // and nothing in this applet mixes writing directions within a string.
    loader.set_use_isolating(false);
    loader
});

/// Switches [`LANGUAGE_LOADER`] to the best match among `requested_languages`.
pub fn init(requested_languages: &[LanguageIdentifier]) {
    let localizer = DefaultLocalizer::new(&*LANGUAGE_LOADER, &Localizations);
    if let Err(why) = localizer.select(requested_languages) {
        eprintln!("error while loading fluent localizations: {why}");
    }
    // `select` builds fresh bundles that isolate again by default.
    LANGUAGE_LOADER.set_use_isolating(false);
}

/// Looks up a localized string by message ID, with optional `name = value` arguments.
#[macro_export]
macro_rules! fl {
    ($message_id:literal) => {{
        i18n_embed_fl::fl!($crate::i18n::LANGUAGE_LOADER, $message_id)
    }};

    ($message_id:literal, $($args:expr),*) => {{
        i18n_embed_fl::fl!($crate::i18n::LANGUAGE_LOADER, $message_id, $($args), *)
    }};
}
