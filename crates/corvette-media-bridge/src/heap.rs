#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HeapBytes {
    pub in_use: u64,
    pub free_held: u64,
}

/// The C allocator's figures for this process, every arena included; `None` where the allocator does not report them.
#[must_use]
pub fn heap_bytes() -> Option<HeapBytes> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: mallinfo2 takes no arguments, reads only glibc's own malloc bookkeeping and returns it by value.
        let info = unsafe { libc::mallinfo2() };
        Some(HeapBytes {
            in_use: u64::try_from(info.uordblks)
                .ok()?
                .checked_add(u64::try_from(info.hblkhd).ok()?)?,
            free_held: u64::try_from(info.fordblks).ok()?,
        })
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        None
    }
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod tests {
    use super::heap_bytes;

    const MIB: u64 = 1 << 20;
    static HEAP_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn the_allocator_answers_heap_bytes_for_this_process() {
        let _guard = HEAP_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let heap = heap_bytes().expect("glibc reports its heap");
        assert!(heap.in_use > 0, "in use read as {}", heap.in_use);
    }

    #[test]
    fn in_use_grows_while_a_sixty_four_mebibyte_allocation_is_held() {
        let _guard = HEAP_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = heap_bytes().expect("glibc reports its heap").in_use;
        let held = vec![7_u8; 64 << 20];
        let during = heap_bytes().expect("glibc reports its heap").in_use;
        let need = before.saturating_add(32 * MIB);
        assert!(
            during >= need,
            "a held 64 MiB allocation left in use at {during} from {before}, needing {need}"
        );
        assert_eq!(std::hint::black_box(&held).len(), 64 << 20);
    }

    #[test]
    fn held_free_is_present_after_a_thread_frees_many_one_mebibyte_boxes() {
        let _guard = HEAP_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The warm round raises glibc's mmap threshold so the boxes come from the arena, a held guard stops each
        // freed box merging into a hole glibc hands back, and the arena is reclaimed when the thread ends.
        std::thread::spawn(|| {
            let warm: Vec<Vec<u8>> = (0..32).map(|_| vec![3_u8; 1 << 20]).collect();
            drop(warm);
            let mut guards: Vec<Vec<u8>> = Vec::new();
            let mut boxes: Vec<Vec<u8>> = Vec::new();
            for _ in 0..32 {
                boxes.push(vec![3_u8; 1 << 20]);
                guards.push(vec![1_u8; 4096]);
            }
            drop(boxes);
            let heap = heap_bytes().expect("glibc reports its heap");
            assert!(
                heap.free_held >= 16 * MIB,
                "freed boxes left held-free at {}",
                heap.free_held
            );
            assert_eq!(guards.len(), 32);
        })
        .join()
        .expect("the allocating thread ends");
    }
}
