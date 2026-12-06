use can_dbc::encodings::{GB18030, UTF_8};

use crate::error::{Error, Result};

pub fn decode_dbc_text(bytes: &[u8]) -> Result<String> {
    let (text, had_errors) = UTF_8.decode_with_bom_removal(bytes);
    if !had_errors {
        return Ok(text.into_owned());
    }

    GB18030
        .decode_without_bom_handling_and_without_replacement(bytes)
        .map(|c| c.into_owned())
        .ok_or(Error::DbcEncoding)
}
