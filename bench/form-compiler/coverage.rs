//! Standalone file acceptance is a necessary, not sufficient, compatibility
//! check. No corpus code generation or execution is allowed here.
use super::FilePilot;
use std::io::{Cursor, Read};

#[test]
fn committed_client_file_coverage() {
    fn count(data: &mut Cursor<&[u8]>) -> usize {
        let mut n = [0; 4];
        data.read_exact(&mut n).unwrap();
        u32::from_le_bytes(n) as usize
    }
    let bytes = include_bytes!("corpus.bin");
    let split = bytes.iter().position(|&c| c == b'\n').unwrap();
    let revision = std::str::from_utf8(&bytes[..split]).unwrap();
    let mut data = Cursor::new(&bytes[split + 1..]);
    let files = count(&mut data);
    assert!(files > 0);
    let mut total = 0;
    let mut counts = [0usize; 15];
    for _ in 0..files {
        let len = count(&mut data);
        let mut source = vec![0; len];
        data.read_exact(&mut source).unwrap();
        total += len;
        // Even a minimal supported declaration needs more than 12 bytes.
        let cap = (len / 12 + 1).next_power_of_two().min(65536);
        let mut file = FilePilot::new(cap);
        let status = file.check(std::str::from_utf8(&source).unwrap());
        assert_eq!(file.p.generation(), u64::from(status == 0));
        assert_eq!(file.p.emitted(), 0);
        assert!(!file.p.executable);
        counts[status] += 1;
    }
    assert_eq!(data.position() as usize, data.get_ref().len());
    assert_eq!(counts.iter().sum::<usize>(), files);
    println!(
        "coverage rev={revision} accepted={}/{files} bytes={total} by_status={counts:?}",
        counts[0]
    );
}
