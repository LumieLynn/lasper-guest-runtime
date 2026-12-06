use super::MappedVec;

#[test]
fn reclaim_discards_only_unused_pages_and_keeps_capacity() {
    const RECORD_BYTES: usize = 1024;
    let page_size = unsafe { libc::getauxval(libc::AT_PAGESZ) } as usize;
    let records_per_page = page_size / RECORD_BYTES;
    let peak_len = 5 * records_per_page - 1;
    let mut records = MappedVec::<[u8; RECORD_BYTES]>::new();
    records.reserve_capacity(peak_len).unwrap();
    for _ in 0..peak_len {
        records.push([1; RECORD_BYTES]);
    }
    let address = records.as_ptr();

    let live_len = records_per_page + 1;
    while records.len() > live_len {
        records.remove(records.len() - 1);
    }
    records.reclaim_unused(page_size);

    let mut residency = [0u8; 5];
    assert_eq!(
        unsafe {
            libc::mincore(
                address.cast_mut().cast(),
                residency.len() * page_size,
                residency.as_mut_ptr().cast(),
            )
        },
        0
    );
    assert_eq!(residency.map(|page| page & 1), [1, 1, 0, 0, 0]);
    assert!(records.iter().all(|record| *record == [1; RECORD_BYTES]));

    records.reserve_capacity(peak_len).unwrap();
    for _ in live_len..peak_len {
        records.push([2; RECORD_BYTES]);
    }
    assert_eq!(records.as_ptr(), address);
    assert_eq!(records[peak_len - 1], [2; RECORD_BYTES]);
}
