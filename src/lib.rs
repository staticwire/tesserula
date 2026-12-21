//! Keeps a signed-in `YouTube` session for yt-dlp.
//!
//! The session comes from a sign-in in a browser profile that nothing else
//! uses, and the browser closes after the cookies are exported. Sessions
//! made this way stay valid for more than nine days on a datacenter IP with
//! no refresh at all.

pub mod browser;
pub mod cdp;
pub mod check;
pub mod jar;
pub mod remote;

pub use browser::{SignIn, SignInConfig, SignedIn};
pub use check::{SessionState, check};
pub use jar::{Cookie, Jar};
pub use remote::{RemoteSignIn, SignInPage};
