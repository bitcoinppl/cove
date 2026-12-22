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

    /// Returns the bytes of the message left after its first `parsed` bytes,
    /// or `None` if the message is shorter than that
    pub(crate) const fn remaining_after(self, parsed: u16) -> Option<u16> {
        self.full_message_length.checked_sub(parsed)
    }

    /// Adds the bytes a record needs beyond the declared message, returning
    /// `None` if the combined message length overflows `u16`
    pub(crate) fn extended_by(self, missing: usize) -> Option<Self> {
        let missing = u16::try_from(missing).ok()?;
        let full_message_length = self.full_message_length.checked_add(missing)?;

        Some(Self { full_message_length, ..self })
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    const MAX: u128 = u16::MAX as u128;

    fn any_info() -> MessageInfo {
        MessageInfo { full_message_length: kani::any(), payload_length: kani::any() }
    }

    fn check_total(rule: fn(u16, u16) -> Option<MessageInfo>) {
        let payload: u16 = kani::any();
        let header: u16 = kani::any();
        let total = u128::from(payload) + u128::from(header);
        kani::cover!(total == MAX);
        kani::cover!(total == MAX + 1);

        match rule(payload, header) {
            Some(info) => {
                assert!(u128::from(info.full_message_length) == total);
                assert!(info.payload_length == payload);
            }

            None => assert!(total > MAX),
        }
    }

    fn check_extension(rule: fn(MessageInfo, usize) -> Option<MessageInfo>) {
        let info = any_info();
        let missing: usize = kani::any();
        let total = u128::from(info.full_message_length) + missing as u128;
        kani::cover!(total == MAX && missing > 0);
        kani::cover!(total == MAX + 1);
        kani::cover!(missing > usize::from(u16::MAX));

        match rule(info, missing) {
            Some(extended) => {
                assert!(u128::from(extended.full_message_length) == total);
                assert!(extended.payload_length == info.payload_length);
            }

            None => assert!(total > MAX),
        }
    }

    #[kani::proof]
    fn message_total() {
        check_total(MessageInfo::try_new);
    }

    #[kani::proof]
    fn message_extension() {
        check_extension(MessageInfo::extended_by);
    }

    #[kani::proof]
    fn message_remainder() {
        let info = any_info();
        let parsed: u16 = kani::any();
        let remaining = i128::from(info.full_message_length) - i128::from(parsed);
        kani::cover!(remaining == 0);
        kani::cover!(remaining == -1);

        match info.remaining_after(parsed) {
            Some(left) => assert!(i128::from(left) == remaining),
            None => assert!(remaining < 0),
        }
    }

    // the rules before checked lengths wrapped in release builds. each must keep failing the
    // assertion its replacement passes

    #[kani::proof]
    #[kani::should_panic]
    fn wrapping_total_is_rejected() {
        check_total(|payload_length, header| {
            let full_message_length = payload_length.wrapping_add(header);
            Some(MessageInfo { full_message_length, payload_length })
        });
    }

    #[kani::proof]
    #[kani::should_panic]
    fn wrapping_extension_is_rejected() {
        check_extension(|info, missing| {
            let full_message_length = info.full_message_length.wrapping_add(missing as u16);
            Some(MessageInfo { full_message_length, ..info })
        });
    }
}
