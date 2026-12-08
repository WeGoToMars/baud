//! Consoles: the link to the guest's screen, fitting it to the view, typing, pop-out windows and
//! recordings.

use std::time::Duration;

// The link (how soon a silent one is pinged is `CONSOLE_PING_AFTER`).

/// The longest a console's TCP and TLS connect and WebSocket upgrade may take.
pub const RFB_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// The longest wait from the WebSocket upgrade to ServerInit. A stuck MKS backend never sends
/// ServerInit.
pub const RFB_INIT_TIMEOUT: Duration = Duration::from_secs(8);
/// After this long without hearing from the server, even a ping's answer, the link or the
/// server is gone.
pub const RFB_SILENCE: Duration = Duration::from_secs(15);
/// Past this many changed rectangles, the whole screen counts as changed: Rune uploads a whole
/// image past 64 anyway, and a long list costs more to walk than it saves.
pub const DAMAGE_RECTS: usize = 64;

// Fitting the guest's resolution to the view.

/// How long the view's size has to hold still before the guest is asked to match it. A window
/// being dragged larger reports every few pixels; the guest gets the size it ends at.
pub const FIT_SETTLE: Duration = Duration::from_millis(400);
/// How long the guest gets to take a new resolution before a fit counts as falling short.
/// Windows with VMware Tools takes well under a second.
pub const FIT_CHECK: Duration = Duration::from_secs(3);
/// How often a fit looks whether the guest took the size.
pub const FIT_POLL: Duration = Duration::from_millis(100);
/// The smallest resolution a fit asks the guest for. A view smaller than this shows the guest
/// scaled down. Few guests work well below this size, and Windows needs 800 × 600 for its
/// setup screens.
pub const FIT_MIN: (u16, u16) = (640, 480);

// Typing and the wheel.

/// How long typing waits between key events: Shift down, the key down, the key up, Shift up.
/// About 30 characters a second, slow enough for firmware setup screens and boot loaders, which
/// drop keys that come faster than they poll.
pub const TYPE_INTERVAL: Duration = Duration::from_millis(15);
/// How often typing asks the view to rebuild with its progress.
pub const TYPE_PROGRESS_EVERY: Duration = Duration::from_millis(100);
/// The longest delay between keys the Type dialog offers, in milliseconds.
pub const TYPE_DELAY_MOST_MS: u32 = 200;
/// Wheel travel, in points, that counts as one click for a point-precise wheel (a trackpad). A
/// notched mouse wheel is counted in notches instead: points per notch differ by platform.
pub const WHEEL_NOTCH: f32 = 40.0;

// Windows and recordings.

/// How many consoles can be in windows at once.
pub const WINDOW_SLOTS: usize = 4;
/// The most frames a second a recording takes.
pub const RECORDING_FPS: u32 = 30;
/// How many of ffmpeg's last error lines a failed recording shows.
pub const RECORDING_ERROR_LINES: usize = 5;
/// How long quitting waits for recordings to finish their files.
pub const RECORDING_QUIT_WAIT: Duration = Duration::from_secs(3);
