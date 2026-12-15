//! Loading indicators that only show for slow operations
//!
//! A fast operation finishes before its indicator appears, so it never flashes one, and a
//! slow one keeps its indicator up long enough to read as deliberate

use crate::app::reconcile::{Update, Updater};
use std::future::Future;
use tokio::time::{Duration, Instant, sleep};

/// When a loading indicator appears, and how long it stays once it has
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadingIndicatorTiming {
    /// How long an operation runs before its indicator shows
    pub delay: Duration,

    /// How long a shown indicator stays, however soon the operation finishes after it
    pub minimum_display: Duration,
}

impl LoadingIndicatorTiming {
    /// The app's loading popup
    pub const POPUP: Self =
        Self { delay: Duration::from_millis(50), minimum_display: Duration::from_millis(350) };
}

/// Runs `operation`, calling `show` only once it outlasts [`LoadingIndicatorTiming::delay`]
///
/// After `show`, the result waits until the indicator has shown for
/// [`LoadingIndicatorTiming::minimum_display`]. Returns it with whether `show` ran, so the
/// caller knows to hide the indicator
pub async fn with_delayed_indicator<F, T>(
    timing: LoadingIndicatorTiming,
    operation: F,
    show: impl FnOnce(),
) -> (T, bool)
where
    F: Future<Output = T>,
{
    tokio::pin!(operation);

    // biased checks operation completion first, avoiding the indicator for fast operations
    let shown_at = tokio::select! {
        biased;

        result = &mut operation => return (result, false),
        () = sleep(timing.delay) => {
            show();
            Instant::now()
        }
    };

    let result = operation.await;

    let elapsed = shown_at.elapsed();
    if elapsed < timing.minimum_display {
        sleep(timing.minimum_display - elapsed).await;
    }

    (result, true)
}

/// Runs an async operation with conditional loading popup
pub async fn with_loading_popup<F, T, E>(operation: F) -> Result<T, E>
where
    F: Future<Output = Result<T, E>>,
{
    let show = || Updater::send_update(Update::ShowLoadingPopup);
    let (result, shown) =
        with_delayed_indicator(LoadingIndicatorTiming::POPUP, operation, show).await;

    if shown {
        Updater::send_update(Update::HideLoadingPopup);
    }

    result
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use tokio::time::{Duration, Instant, sleep};

    use super::{LoadingIndicatorTiming, with_delayed_indicator};

    const TIMING: LoadingIndicatorTiming = LoadingIndicatorTiming {
        delay: Duration::from_millis(400),
        minimum_display: Duration::from_millis(500),
    };

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn fast_operation_never_shows_the_indicator() {
        let shows = Cell::new(0);
        let start = Instant::now();

        let (result, shown) = with_delayed_indicator(
            TIMING,
            async {
                sleep(Duration::from_millis(200)).await;
                7
            },
            || shows.set(shows.get() + 1),
        )
        .await;

        assert_eq!((result, shown, shows.get()), (7, false, 0));
        assert_eq!(start.elapsed(), Duration::from_millis(200));
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn slow_operation_keeps_the_indicator_for_its_minimum() {
        let shows = Cell::new(0);
        let start = Instant::now();

        // the indicator shows at 400ms and the operation ends at 450ms, so the result waits
        // until the indicator has been up for 500ms
        let (result, shown) = with_delayed_indicator(
            TIMING,
            async {
                sleep(Duration::from_millis(450)).await;
                7
            },
            || shows.set(shows.get() + 1),
        )
        .await;

        assert_eq!((result, shown, shows.get()), (7, true, 1));
        assert_eq!(start.elapsed(), Duration::from_millis(900));
    }
}
