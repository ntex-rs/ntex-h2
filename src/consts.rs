use ntex_bytes::{ByteString, Bytes};
use ntex_util::time::Seconds;

use crate::frame::DEFAULT_INITIAL_WINDOW_SIZE;

pub(crate) const MAX_WINDOW_SIZE: i32 = i32::MAX;
pub(crate) const DEFAULT_MAX_HEADERS: usize = 96;
pub(crate) const DEFAULT_MAX_CONCURRENT_STREAMS: u32 = 256;
// assumed peer limit until its `SETTINGS` arrive; RFC 9113 §6.5.2 recommends
// no smaller than 100
pub(crate) const DEFAULT_REMOTE_MAX_CONCURRENT_STREAMS: u32 = 100;
// an idle connection frees a stream map that held more streams than this
pub(crate) const IDLE_STREAMS_MAX: usize = 2 * DEFAULT_MAX_CONCURRENT_STREAMS as usize;
pub(crate) const DEFAULT_RESET_STREAM_MAX: usize = 32;
// number of recent peer streams the rapid-reset ratio is measured over
pub(crate) const RESET_RATIO_WINDOW: u32 = 1024;
pub(crate) const DEFAULT_RESET_STREAM_SECS: Seconds = Seconds(30);
// limit of consecutive empty `DATA` frames that do not end the stream; they use
// no receive window. Reaching it fails the connection with `ENHANCE_YOUR_CALM`
pub(crate) const MAX_EMPTY_DATA_FRAMES: u8 = 10;
// limit of unread interim (`1xx`) responses per client stream; they use no receive
// window. The oldest one is dropped once it is reached
pub(crate) const MAX_QUEUED_INTERIM: usize = 16;
pub(crate) const DEFAULT_CONNECTION_WINDOW_SIZE: i32 = 4_194_304;
// largest size a stream receive window grows to by doubling, unless the application sets
// the window size
pub(crate) const MAX_GROWN_WINDOW_SIZE: i32 = 16 * DEFAULT_INITIAL_WINDOW_SIZE;
pub(crate) const DEFAULT_SETTINGS_MAX_HEADER_LIST_SIZE: u32 = 48 * 1024;
pub(crate) const DEFAULT_MAX_COUNTINUATIONS: usize = 5;
pub(crate) const DEFAULT_CAPACITY_TIMEOUT: Seconds = Seconds(5);
// output that frames received during write backpressure can always add, however
// small the backpressure watermark is
pub(crate) const MIN_BACKPRESSURE_OUTPUT: usize = 64 * 1024;

// bounds of the in-flight service calls limit, see `ServiceConfig::max_inflight_calls()`.
// Each waiting publish call holds one of the 65,535 wakers of the io
pub(crate) const MIN_INFLIGHT_CALLS: u32 = 8 * 1024;
pub(crate) const MAX_INFLIGHT_CALLS: u32 = 32 * 1024;

pub(crate) const PREFACE_LEN: usize = 24;
pub(crate) const PREFACE: Bytes = Bytes::from_static(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");

pub(crate) const HTTP_SCHEME: ByteString = ByteString::from_static("http");
pub(crate) const HTTPS_SCHEME: ByteString = ByteString::from_static("https");
