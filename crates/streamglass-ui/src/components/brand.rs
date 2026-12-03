//! Streamglass artwork shared by the toolbar and About window.

use std::sync::{Arc, LazyLock};

use crate::zoom::px;
use gpui_kit::{Image, ImageFormat, Img, Styled as _, img};

static LOGO: LazyLock<Arc<Image>> = LazyLock::new(|| {
    Arc::new(Image::from_bytes(
        ImageFormat::Png,
        include_bytes!("../../../../assets/streamglass.png").to_vec(),
    ))
});

pub(crate) fn logo(size: f32) -> Img {
    img(Arc::clone(&LOGO)).size(px(size)).flex_none()
}
