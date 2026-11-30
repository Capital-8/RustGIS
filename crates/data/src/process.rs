//! Reading what a program started on the desktop prints, within a limit.

/// The most of a program's standard output, and of its standard error, that is kept.
pub const PIPE_LIMIT: u64 = 64 << 20;

/// Reads `pipe` to its end on a thread of its own, keeping its first `limit` bytes and reading
/// the rest into the void, so a program that prints without end can't fill the memory, and
/// can't block on a full pipe either. The thread answers the bytes kept and whether any were
/// left out; a thread the system refuses is the error.
pub fn drain_bounded(
    mut pipe: impl std::io::Read + Send + 'static,
    limit: u64,
) -> std::io::Result<std::thread::JoinHandle<(Vec<u8>, bool)>> {
    use std::io::Read as _;
    std::thread::Builder::new().spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.by_ref().take(limit).read_to_end(&mut buf);
        let rest = std::io::copy(&mut pipe, &mut std::io::sink()).unwrap_or(0);
        (buf, rest > 0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exactly the limit is kept whole and said uncut; one byte more is cut to the limit and said.
    #[test]
    fn a_pipe_is_kept_to_its_limit_and_says_when_cut() {
        let (kept, cut) = drain_bounded(std::io::Cursor::new(vec![7u8; 10]), 10).unwrap().join().unwrap();
        assert_eq!((kept.len(), cut), (10, false));
        let (kept, cut) = drain_bounded(std::io::Cursor::new(vec![7u8; 11]), 10).unwrap().join().unwrap();
        assert_eq!((kept.len(), cut), (10, true));
    }
}
