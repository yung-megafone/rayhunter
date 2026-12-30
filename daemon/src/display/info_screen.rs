//! A full-screen layout showing battery and connection status, with the recording/warning state
//! as a colored header and border.

use std::convert::Infallible;
use std::path::PathBuf;
use std::time::Duration;

use embedded_graphics::{
    geometry::Dimensions as _,
    mono_font::{
        MonoTextStyle,
        ascii::{FONT_9X18_BOLD, FONT_10X20},
    },
    pixelcolor::Rgb888,
    prelude::*,
    primitives::{PrimitiveStyle, Rectangle, Triangle},
    text::{Alignment, Baseline, Text, TextStyleBuilder},
};
use log::debug;
use rayhunter::analysis::analyzer::EventType;
use rayhunter::sim::{self, NetworkStatus, Rat};
use tokio::sync::watch;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::battery::{BatteryState, get_battery_status_from};
use crate::config;
use crate::display::DisplayState;
use crate::display::generic_framebuffer::{Dimensions, display_style_from_state};
use crate::radio_activity;

const POLL_INTERVAL: Duration = Duration::from_secs(10);
const LOW_BATTERY_LEVEL: u8 = 10;
const BORDER: u32 = 3;
const HEADER_HEIGHT: u32 = 24;

/// `None` means unknown, either because it hasn't been read yet or because reading it failed.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct InfoStatus {
    pub battery: Option<BatteryState>,
    pub network: Option<NetworkStatus>,
    /// The technology of the cell the modem is receiving, whether or not it's registered there
    pub listening_to: Option<Rat>,
}

/// Poll battery and connection status for as long as the returned sender's value is true. The
/// status is reset to unknown while polling is off, so that old readings are never shown.
pub fn run_status_poller(
    task_tracker: &TaskTracker,
    config: &config::Config,
    shutdown_token: CancellationToken,
) -> (watch::Sender<bool>, watch::Receiver<InfoStatus>) {
    let (visible_tx, mut visible_rx) = watch::channel(true);
    let (status_tx, status_rx) = watch::channel(InfoStatus::default());
    let device = config.device.clone();
    let battery_path = config.battery_level_path.as_ref().map(PathBuf::from);

    task_tracker.spawn(async move {
        let poll = async {
            // Callers that never turn the screen off may drop the sender.
            let mut sender_alive = true;
            loop {
                let visible = *visible_rx.borrow_and_update();
                if visible {
                    let battery = get_battery_status_from(&device, battery_path.as_deref())
                        .await
                        .inspect_err(|e| debug!("failed to read battery status: {e}"))
                        .ok();
                    status_tx.send_modify(|status| {
                        status.battery = battery;
                        status.listening_to = radio_activity::listening_to();
                    });
                    let network = sim::network_status(&device)
                        .await
                        .inspect_err(|e| debug!("failed to read network status: {e}"))
                        .ok();
                    status_tx.send_modify(|status| status.network = network);
                } else {
                    status_tx.send_replace(InfoStatus::default());
                }
                tokio::select! {
                    res = visible_rx.changed(), if sender_alive => sender_alive = res.is_ok(),
                    _ = tokio::time::sleep(POLL_INTERVAL), if visible => {}
                }
            }
        };
        tokio::select! {
            _ = shutdown_token.cancelled() => {}
            _ = poll => {}
        }
    });
    (visible_tx, status_rx)
}

struct Canvas {
    size: Size,
    pixels: Vec<(u8, u8, u8)>,
}

impl OriginDimensions for Canvas {
    fn size(&self) -> Size {
        self.size
    }
}

impl DrawTarget for Canvas {
    type Color = Rgb888;
    type Error = Infallible;

    fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Infallible>
    where
        I: IntoIterator<Item = Pixel<Rgb888>>,
    {
        let bounds = self.bounding_box();
        for Pixel(point, color) in pixels {
            if bounds.contains(point) {
                let index = point.y as usize * self.size.width as usize + point.x as usize;
                self.pixels[index] = (color.r(), color.g(), color.b());
            }
        }
        Ok(())
    }
}

fn header_text(state: DisplayState) -> &'static str {
    match state {
        DisplayState::Paused => "PAUSED",
        DisplayState::Recording => "RECORDING",
        DisplayState::WarningDetected { event_type } => match event_type {
            EventType::Informational => "RECORDING",
            EventType::Low => "LOW WARN",
            EventType::Medium => "MEDIUM WARN",
            EventType::High => "HIGH WARN",
        },
    }
}

fn rat_text(rat: Rat) -> &'static str {
    match rat {
        Rat::Gsm => "2G",
        Rat::Umts => "3G",
        Rat::Lte => "LTE",
        Rat::Other => "Cellular",
    }
}

/// With an inactive SIM the modem never registers, but it still listens to a cell, which is all
/// that recording needs.
fn network_text(status: &InfoStatus) -> (&'static str, &'static str) {
    match (status.network, status.listening_to) {
        (Some(NetworkStatus::Registered(rat)), _) => (rat_text(rat), "Connected"),
        (_, Some(rat)) => (rat_text(rat), "Listening"),
        (Some(NetworkStatus::Searching), None) => ("Searching", ""),
        (Some(NetworkStatus::NoService), None) => ("No Signal", ""),
        (None, None) => ("--", ""),
    }
}

/// Render a full frame, in the layout that `GenericFramebuffer::write_buffer` expects.
pub fn render(
    dimensions: Dimensions,
    state: DisplayState,
    colorblind_mode: bool,
    status: &InfoStatus,
) -> Vec<(u8, u8, u8)> {
    let size = Size::new(dimensions.width, dimensions.height);
    let mut canvas = Canvas {
        size,
        pixels: vec![(0, 0, 0); (size.width * size.height) as usize],
    };
    let Ok(()) = draw(&mut canvas, state, colorblind_mode, status);
    canvas.pixels
}

fn draw(
    canvas: &mut Canvas,
    state: DisplayState,
    colorblind_mode: bool,
    status: &InfoStatus,
) -> Result<(), Infallible> {
    let (r, g, b) = display_style_from_state(state, colorblind_mode).0.rgb();
    let alert = Rgb888::new(r, g, b);
    let size = canvas.size;
    let center = size.width as i32 / 2;
    let centered = TextStyleBuilder::new()
        .alignment(Alignment::Center)
        .baseline(Baseline::Middle)
        .build();
    let body = MonoTextStyle::new(&FONT_10X20, Rgb888::WHITE);

    // Header and border
    canvas.fill_solid(&canvas.bounding_box(), alert)?;
    canvas.fill_solid(
        &Rectangle::new(
            Point::new(BORDER as i32, HEADER_HEIGHT as i32),
            Size::new(
                size.width - 2 * BORDER,
                size.height - HEADER_HEIGHT - BORDER,
            ),
        ),
        Rgb888::BLACK,
    )?;
    // Blue is the only status color too dark for black text.
    let header_color = if (r, g) == (0, 0) {
        Rgb888::WHITE
    } else {
        Rgb888::BLACK
    };
    Text::with_text_style(
        header_text(state),
        Point::new(center, HEADER_HEIGHT as i32 / 2),
        MonoTextStyle::new(&FONT_9X18_BOLD, header_color),
        centered,
    )
    .draw(canvas)?;

    // Battery
    draw_battery_icon(canvas, Point::new(center - 26, 32), status.battery)?;
    let level = match status.battery {
        Some(battery) => format!("{}%", battery.level),
        None => "--%".to_string(),
    };
    Text::with_text_style(&level, Point::new(center, 68), body, centered).draw(canvas)?;

    // Connection
    let (network, detail) = network_text(status);
    Text::with_text_style(network, Point::new(center, 92), body, centered).draw(canvas)?;
    Text::with_text_style(detail, Point::new(center, 112), body, centered).draw(canvas)?;
    Ok(())
}

fn draw_battery_icon(
    canvas: &mut Canvas,
    top_left: Point,
    battery: Option<BatteryState>,
) -> Result<(), Infallible> {
    const WIDTH: u32 = 48;
    const HEIGHT: u32 = 22;
    let white = PrimitiveStyle::with_stroke(Rgb888::WHITE, 2);
    Rectangle::new(top_left, Size::new(WIDTH, HEIGHT))
        .into_styled(white)
        .draw(canvas)?;
    canvas.fill_solid(
        &Rectangle::new(top_left + Point::new(WIDTH as i32 + 1, 6), Size::new(3, 10)),
        Rgb888::WHITE,
    )?;
    let Some(battery) = battery else {
        return Ok(());
    };

    let low = battery.level <= LOW_BATTERY_LEVEL && !battery.is_plugged_in;
    let fill = if low {
        Rgb888::RED
    } else {
        Rgb888::new(0, 0xa0, 0)
    };
    let inner_width = WIDTH - 6;
    canvas.fill_solid(
        &Rectangle::new(
            top_left + Point::new(3, 3),
            Size::new(
                inner_width * u32::from(battery.level.min(100)) / 100,
                HEIGHT - 6,
            ),
        ),
        fill,
    )?;

    if battery.is_plugged_in {
        let bolt = PrimitiveStyle::with_fill(Rgb888::YELLOW);
        let at = |x, y| top_left + Point::new(x, y);
        Triangle::new(at(27, 2), at(17, 12), at(25, 12))
            .into_styled(bolt)
            .draw(canvas)?;
        Triangle::new(at(21, 19), at(31, 9), at(23, 9))
            .into_styled(bolt)
            .draw(canvas)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: (u8, u8, u8) = (0xff, 0, 0);
    const GREEN: (u8, u8, u8) = (0, 0xff, 0);

    fn frame(state: DisplayState, status: InfoStatus) -> Vec<(u8, u8, u8)> {
        let dimensions = Dimensions {
            height: 128,
            width: 128,
        };
        render(dimensions, state, false, &status)
    }

    fn status(level: u8, is_plugged_in: bool, network: NetworkStatus) -> InfoStatus {
        InfoStatus {
            battery: Some(BatteryState {
                level,
                is_plugged_in,
            }),
            network: Some(network),
            listening_to: None,
        }
    }

    fn listening(level: u8, is_plugged_in: bool) -> InfoStatus {
        InfoStatus {
            listening_to: Some(Rat::Lte),
            ..status(level, is_plugged_in, NetworkStatus::NoService)
        }
    }

    const HIGH: DisplayState = DisplayState::WarningDetected {
        event_type: EventType::High,
    };

    #[test]
    fn frame_has_alert_colored_border() {
        for (state, color) in [(DisplayState::Recording, GREEN), (HIGH, RED)] {
            let frame = frame(state, InfoStatus::default());
            assert_eq!(frame.len(), 128 * 128);
            for corner in [0, 127, 127 * 128, 127 * 128 + 127] {
                assert_eq!(frame[corner], color);
            }
        }
    }

    #[test]
    fn frame_reflects_status() {
        let base = status(50, false, NetworkStatus::NoService);
        for other in [
            InfoStatus::default(),
            status(25, false, NetworkStatus::NoService),
            status(50, true, NetworkStatus::NoService),
            status(50, false, NetworkStatus::Registered(Rat::Lte)),
        ] {
            assert_ne!(
                frame(DisplayState::Recording, base),
                frame(DisplayState::Recording, other)
            );
        }
    }

    #[test]
    fn listening_does_not_require_registration() {
        assert_eq!(network_text(&listening(50, false)), ("LTE", "Listening"));
        let mut status = listening(50, false);
        status.network = None;
        assert_eq!(network_text(&status), ("LTE", "Listening"));
        status.network = Some(NetworkStatus::Registered(Rat::Lte));
        assert_eq!(network_text(&status), ("LTE", "Connected"));
        status.network = Some(NetworkStatus::NoService);
        status.listening_to = None;
        assert_eq!(network_text(&status), ("No Signal", ""));
    }

    #[test]
    fn text_fits_inside_border() {
        for network in [
            NetworkStatus::Registered(Rat::Other),
            NetworkStatus::Searching,
            NetworkStatus::NoService,
        ] {
            let frame = frame(DisplayState::Recording, status(100, true, network));
            for row in HEADER_HEIGHT as usize..128 {
                assert_eq!(frame[row * 128 + 2], GREEN);
                assert_eq!(frame[row * 128 + 125], GREEN);
            }
        }
        assert!("MEDIUM WARN".len() * 9 <= 128);
    }

    /// Writes sample frames as PNGs, to check the layout by eye:
    /// `INFO_SCREEN_PREVIEW_DIR=/some/dir cargo test -p rayhunter-daemon --lib -- --ignored preview`
    #[test]
    #[ignore]
    fn preview() {
        let dir = PathBuf::from(std::env::var("INFO_SCREEN_PREVIEW_DIR").unwrap());
        let medium = DisplayState::WarningDetected {
            event_type: EventType::Medium,
        };
        let samples = [
            (DisplayState::Recording, listening(100, true)),
            (medium, listening(50, false)),
            (HIGH, status(10, false, NetworkStatus::NoService)),
            (DisplayState::Paused, InfoStatus::default()),
        ];
        for (i, (state, status)) in samples.into_iter().enumerate() {
            let pixels = frame(state, status);
            let raw = pixels.into_iter().flat_map(|(r, g, b)| [r, g, b]).collect();
            image::RgbImage::from_raw(128, 128, raw)
                .unwrap()
                .save(dir.join(format!("{i}.png")))
                .unwrap();
        }
    }
}
