//! Read-only mail parsing for the mail ingress: no network, no credentials and
//! no writes to a mail store.

// - [`profile`]: inbox and sent folders of a Thunderbird profile.
// - [`envelope`]: MIME parsing into the normalised envelope.

mod date;
pub mod envelope;
pub mod mime;
pub mod profile;
mod scoped_fs;
#[cfg(test)]
mod testdir;

pub use profile::MailFolder;
