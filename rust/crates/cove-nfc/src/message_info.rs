#[derive(Debug, PartialEq, Eq, Clone, Copy, uniffi::Record)]
pub struct MessageInfo {
    /// The payload length of the message, including the header info
    pub full_message_length: u16,

    /// The payload length of the message, reported in the info header
    /// This is the length of the payload, without the header info
    pub payload_length: u16,
}

impl MessageInfo {
    /// Creates a `MessageInfo` from the payload and parsed header lengths,
    /// returning `None` if the combined message length overflows `u16`
    #[must_use]
    pub const fn try_new(payload_length: u16, header_length: u16) -> Option<Self> {
        let Some(full_message_length) = payload_length.checked_add(header_length) else {
            return None;
        };

        Some(Self { payload_length, full_message_length })
    }
}
