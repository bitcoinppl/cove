use cove_types::transaction::TransactionDirection::{Incoming, Outgoing};

use crate::{
    color::{
        FfiColor::{self, Black, CoolGray, Gray, Green, White},
        FfiOpacity,
    },
    color_scheme::FfiColorScheme::{self, Dark, Light},
    transaction::{
        TransactionDirection,
        TransactionState::{self, Confirmed, Pending},
    },
};

const OPAQUE: FfiOpacity = FfiOpacity(100);

#[derive(Clone, Default, uniffi::Object)]
pub struct HeaderIconPresenter {}

#[uniffi::export]
impl HeaderIconPresenter {
    #[uniffi::constructor]
    pub const fn new() -> Self {
        Self {}
    }

    #[uniffi::method]
    pub const fn ring_color(
        &self,
        state: TransactionState,
        color_scheme: FfiColorScheme,
        direction: TransactionDirection,
        confirmations: i64,
        ring_number: i64,
    ) -> FfiColor {
        let waiting = match ring_number {
            1 | 2 => confirmations < 4 - ring_number,
            3 => matches!(color_scheme, Light) && confirmations < 1,
            _ => false,
        };

        match (state, direction, color_scheme) {
            (Confirmed, Incoming, _) if !waiting => Green(OPAQUE),
            (_, _, Dark) => White(OPAQUE),
            (Pending, _, Light) => CoolGray(OPAQUE),
            (Confirmed, Outgoing, Light) => Black(OPAQUE),
            (Confirmed, Incoming, Light) => Gray(OPAQUE),
        }
    }

    #[uniffi::method]
    pub const fn icon_color(
        &self,
        state: TransactionState,
        direction: TransactionDirection,
        color_scheme: FfiColorScheme,
        confirmation_count: i64,
    ) -> FfiColor {
        let opacity = match confirmation_count {
            1 => FfiOpacity(50),
            2 => FfiOpacity(80),
            _ => OPAQUE,
        };

        match (state, direction, color_scheme) {
            (Confirmed, Incoming, Dark) => Green(opacity),
            (Confirmed, Outgoing, _) => White(opacity),
            (Pending, _, Light) => Black(FfiOpacity(50)),
            (Confirmed, Incoming, Light) | (Pending, _, Dark) => White(OPAQUE),
        }
    }

    #[uniffi::method]
    const fn background_color(
        &self,
        state: TransactionState,
        direction: TransactionDirection,
        color_scheme: FfiColorScheme,
        confirmation_count: i64,
    ) -> FfiColor {
        let opacity = match confirmation_count {
            1 => FfiOpacity(33),
            2 => FfiOpacity(55),
            _ => OPAQUE,
        };

        match (state, direction, color_scheme) {
            (_, _, Dark) => Black(OPAQUE),
            (Pending, _, Light) => CoolGray(OPAQUE),
            (Confirmed, Incoming, Light) => Green(opacity),
            (Confirmed, Outgoing, Light) => Black(opacity),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incoming_rings_light_up_from_the_outside() {
        let presenter = HeaderIconPresenter::new();
        let green = Green(OPAQUE);
        let white = White(OPAQUE);
        let gray = Gray(OPAQUE);

        for (scheme, count, expected) in [
            (Light, 0, [gray, gray, gray]),
            (Dark, 0, [white, white, green]),
            (Light, 1, [gray, gray, green]),
            (Dark, 2, [white, green, green]),
            (Light, 3, [green; 3]),
        ] {
            let rings = [1, 2, 3]
                .map(|ring| presenter.ring_color(Confirmed, scheme, Incoming, count, ring));

            assert_eq!(rings, expected);
        }
    }

    #[test]
    fn confirmed_icon_and_background_fade_independently() {
        let presenter = HeaderIconPresenter::new();

        for (count, icon, background) in [(1, 50, 33), (2, 80, 55), (3, 100, 100)] {
            assert_eq!(
                presenter.icon_color(Confirmed, Incoming, Dark, count),
                Green(FfiOpacity(icon))
            );
            assert_eq!(presenter.icon_color(Confirmed, Incoming, Light, count), White(OPAQUE));
            assert_eq!(
                presenter.icon_color(Confirmed, Outgoing, Light, count),
                White(FfiOpacity(icon))
            );
            assert_eq!(
                presenter.background_color(Confirmed, Outgoing, Light, count),
                Black(FfiOpacity(background))
            );
            assert_eq!(
                presenter.background_color(Confirmed, Incoming, Light, count),
                Green(FfiOpacity(background))
            );
        }
    }
}
