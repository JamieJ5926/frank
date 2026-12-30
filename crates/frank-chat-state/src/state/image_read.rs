use frank_tui_chat::chat::CardBody;
use frank_types::ToolResultMessage;

use super::{painter_body, shown_text};

/// The body of a successful tool result: a `read` of an image carries the image's facts from
/// `details.image`, and names `model` on the not-sent row when the result says the image was not
/// attached; otherwise the tool's own card body wins over the plain text of the result, which every
/// tool but `bash` shows without untrusted-content tags.
pub(super) fn success_body(
    tool_name: &str,
    result: &ToolResultMessage,
    text: String,
    model: &str,
) -> CardBody {
    if let Some(image) = image_read(tool_name, result, &text, model) {
        return CardBody::Image(image);
    }
    frank_tools::card_dispatch::card_body(tool_name, result.details.as_ref())
        .map(painter_body)
        .or_else(|| {
            frank_tool_api::card::text_body(tool_name, &text, result.details.as_ref())
                .map(painter_body)
        })
        .unwrap_or_else(|| {
            // A command may print a file that holds the tag.
            CardBody::Text(if tool_name == frank_tools::bash::NAME.as_str() {
                text
            } else {
                shown_text(&result.content)
            })
        })
}

/// The image facts a successful `read` result carries in `details.image`, or `None` for any other
/// result. `model` is the active model's `provider/id` name; its id without the provider is carried
/// on the not-sent row when `attached` is false.
fn image_read(
    tool_name: &str,
    result: &ToolResultMessage,
    text: &str,
    model: &str,
) -> Option<frank_tui_chat::chat::model::ImageRead> {
    if tool_name != frank_tools::read::NAME.as_str() || result.is_error {
        return None;
    }
    let image = result.details.as_ref()?.get("image")?;
    let mime = image.get("mimeType")?.as_str()?.to_owned();
    let width = u32::try_from(image.get("width")?.as_u64()?).ok()?;
    let height = u32::try_from(image.get("height")?.as_u64()?).ok()?;
    let bytes = image.get("bytes")?.as_u64()?;
    let attached = image.get("attached")?.as_bool()?;
    Some(frank_tui_chat::chat::model::ImageRead {
        text: text.to_owned(),
        mime,
        width,
        height,
        bytes,
        not_sent: (!attached).then(|| model.split_once('/').map_or(model, |(_, id)| id).to_owned()),
    })
}
