/// Upper bound for explicit local workers and simultaneous SSH connections.
pub const MAX_PARALLELISM: usize = 128;

pub(crate) mod atomic_file;
pub mod bandwidth;
pub mod cas;
pub mod checksum;
pub mod cleanup;
pub mod compress;
pub mod destination;
pub mod error;
pub mod file_metadata;
pub mod framing;
pub mod interrupt;
pub mod io;
pub mod move_file;
pub mod protocol;
pub mod protocol_aead;
pub mod remote;
pub mod resume;
pub mod serve_client;
pub mod session;
pub mod sftp;
pub mod ssh_options;
pub mod star;
pub mod transport;
pub mod traversal;

/// Unsafe as raw characters in terminal text and line-based shell completions.
pub(crate) fn terminal_control(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}
