//! Framework-neutral web debug toolbar logic (currently supporting the php-data-bridge and
//! nckrtl/laravel-toolbar wire format), GPUI-free: `headers` decodes toolbar headers and API
//! receipts, `model` maps the payload to what the bar and panels show, `store` keeps each tab's
//! request history, `feed` orders the sources of a browser tab's data, and the UI that draws it
//! lives in `conn-panel-web-toolbar`.
#![forbid(unsafe_code)]

pub mod feed;
pub mod headers;
pub mod layout;
pub mod model;
pub mod orbit;
pub mod sql;
pub mod store;
