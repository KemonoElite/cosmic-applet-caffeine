mod config;
mod i18n;
mod window;

use crate::window::CaffeineApplet;

fn main() -> cosmic::iced::Result {
    i18n::init(&i18n_embed::DesktopLanguageRequester::requested_languages());
    cosmic::applet::run::<CaffeineApplet>(())
}
