//! The agent server (MCP) and what agent calls may ask for. Many of these numbers are also
//! written in the tools' descriptions, which can't name a constant: change both.

use std::time::Duration;

// The server (`MCP_SSE_KEEP_ALIVE` and `MCP_DISCOVERY_TTL` are with the other timings).

/// The agent server's default port: "BAUD" on a phone keypad.
pub const PORT: u16 = 2283;
/// The largest request body the agent server takes.
pub const REQUEST_BYTES: usize = 1 << 20;
/// How long a copied agent token stays on the clipboard.
pub const TOKEN_ON_CLIPBOARD: Duration = Duration::from_secs(120);
/// How many calls run at once; more wait their turn.
pub const CALLS_AT_ONCE: usize = 8;
/// How often a waiting call reports progress.
pub const PROGRESS_EVERY: Duration = Duration::from_secs(5);

// How long calls wait.

/// How long a call waits before it tells the agent to call again. It applies to the owner's
/// answer to an ask, to a read from the platform, and to `wait_for` when the agent gives no
/// time. It stays under most clients' time limit for one call, which progress reports don't
/// extend. Also in the tool docs ("45").
pub const CALL_WAIT: Duration = Duration::from_secs(45);
/// The longest wait an agent may ask for (`wait_for`, `wait_s`). Also in the tool docs.
pub const WAIT_FOR_MOST: Duration = Duration::from_secs(600);
/// How long a change waits for its platform task before answering that it still runs: under
/// most clients' own limit for a call once an ask is answered.
pub const TASK_WAIT: Duration = Duration::from_secs(120);
/// How long a change then waits for baud's list to show what the task did.
pub const LIST_WAIT: Duration = Duration::from_secs(15);
/// How long `vm_get` and `group_get` wait for what they read, all parts at once: a part the
/// platform is slow with comes back as still reading, so the rest isn't held up.
pub const PART_WAIT: Duration = Duration::from_secs(15);
/// How long a call waits for a machine's permissions or a group's details to be read. Past
/// this, the call goes on with what it already has.
pub const PERMISSIONS_WAIT: Duration = Duration::from_secs(15);
/// How long `activity_cancel` waits for an upload or new machine to stop and clean up.
pub const ACTIVITY_CANCEL_WAIT: Duration = Duration::from_secs(15);

// Asks and the Agents log.

/// The most asks that wait for the owner at once: each is a card in Agents, and an agent
/// looping on new arguments would otherwise pile them up without end.
pub const ASKS_WAITING: usize = 20;
/// Text an agent passed is cut to this many characters where an ask shows it. Also in the tool
/// docs.
pub const ASK_TEXT_CHARS: usize = 80;
/// How many calls the Agents log keeps; older ones drop off.
pub const LOG_CALLS: usize = 500;
/// Characters of a logged call's parameters and results kept: more would only weigh on memory
/// and the window.
pub const LOG_TEXT_CHARS: usize = 4000;
/// How many of the newest logged calls keep their screenshots; older calls drop theirs.
pub const LOG_SHOTS: usize = 50;

// Consoles.

/// How long opening a console waits for its connection and first picture.
pub const CONSOLE_OPEN_WAIT: Duration = Duration::from_secs(20);
/// How often a wait on the console looks again.
pub const CONSOLE_LOOK_EVERY: Duration = Duration::from_millis(50);
/// How long a screenshot waits for the screen to hold still, when the call gives no time. Also
/// in the tool docs.
pub const SCREEN_SETTLE: Duration = Duration::from_millis(500);
/// The most a screenshot waits past its settle time while the screen keeps changing.
pub const SCREEN_SETTLE_MORE: Duration = Duration::from_secs(2);
/// The longest stillness (`settle_ms`) a call may ask a screenshot to wait for.
pub const SCREEN_SETTLE_MOST_MS: u64 = 5000;
/// How long console access given for "30 minutes" lasts. The UI's labels say so too.
pub const CONSOLE_GRANT: Duration = Duration::from_secs(30 * 60);
/// The box agents' screenshots are scaled to fit: about 1,334 of a model's visual tokens, the
/// largest desktop Anthropic recommends for computer use. Also in the tool docs.
pub const SCREENSHOT_BOX: (f64, f64) = (1280.0, 800.0);

// `console_act`. The limits are also in the tool docs.

/// The most actions in one batch.
pub const ACTIONS_MOST: usize = 50;
/// The longest text one `type` action takes, in characters.
pub const TYPE_TEXT_CHARS: usize = 4000;
/// The longest `wait` action, in seconds.
pub const ACTION_WAIT_MOST: f64 = 30.0;
/// The most wheel notches one `scroll` action sends.
pub const SCROLL_NOTCHES_MOST: u32 = 50;
/// The most times one `key` action presses its key.
pub const KEY_REPEAT_MOST: u32 = 100;
/// How often a wait or typing looks for the owner, a cancel and console access.
pub const ACTION_CHECK_EVERY: Duration = Duration::from_millis(100);
/// From moving to a click's spot to pressing there.
pub const BEFORE_CLICK: Duration = Duration::from_millis(30);
/// Between the clicks of a double or triple click.
pub const BETWEEN_CLICKS: Duration = Duration::from_millis(80);
/// How many pointer moves a drag sends with the button held down, [`DRAG_EVERY`] apart.
pub const DRAG_MOVES: i32 = 10;
/// The pause between a drag's pointer moves.
pub const DRAG_EVERY: Duration = Duration::from_millis(15);

// What answers carry.

/// Text longer than this many characters is cut, so one long field can't fill an agent's
/// context. Also in the tool docs.
pub const TEXT_CHARS: usize = 2000;
/// The page size of `vm_list` and `iso_list` when the call gives none. Also in the tool docs.
pub const LIST_PAGE: u32 = 50;
/// The largest page size a call may ask for, in every list tool.
pub const LIST_PAGE_MOST: u32 = 200;
/// The page size of `activity_list` when the call gives none. It is small because a busy
/// account runs hundreds of tasks a day. Also in the tool docs.
pub const ACTIVITY_PAGE: u32 = 20;
/// A machine's newest tasks that `history` shows, unless `detail` is "full".
pub const HISTORY_SHOWN: usize = 10;
/// Without `os_query`, `vm_create_options` lists this many guest OS types, best known first:
/// vSphere knows a few hundred.
pub const OS_TYPES: usize = 25;
/// How many of an org's users a failed owner change names, when none matches.
pub const USERS_NAMED: usize = 20;
/// The longest local path an agent may pass: the ask shows it whole, since a cut path wouldn't
/// say which file is read.
pub const PATH_CHARS: usize = 1024;
