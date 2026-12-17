use blockalloc::BlockPtr;

use crate::constants;
use crate::types::BlockHandle;

/// Safe abstraction around line marking and the object map.
/// Internally it's all raw pointers, bits and bytes in the block.
// ANCHOR: DefBlockMeta
pub struct BlockMeta {
    lines: BlockPtr,
    object_map: BlockPtr,
}
// ANCHOR_END: DefBlockMeta

impl BlockMeta {
    /// Attach to a block, resetting its lines and object map to clean slate state
    ///
    /// The caller must ensure that `block_ptr` points to a valid block whose
    /// metadata has already been initialized. This does NOT reset any metadata
    /// (unlike `BlockMeta::new`), and so is appropriate for reading/updating
    /// metadata for an existing block.
    pub fn _attach_and_reset(block: BlockHandle) -> BlockMeta {
        let mut meta = BlockMeta {
            lines: block.offset(constants::LINE_MARK_START),
            object_map: block.offset(constants::OBJECT_MAP_START),
        };
        meta.reset();
        meta
    }

    /// Attach to an existing block's metadata without resetting it.
    ///
    /// The caller must ensure that `block_ptr` points to a valid block whose
    /// metadata has already been initialized. This does NOT reset any metadata
    /// (unlike `BlockMeta::new`), and so is appropriate for reading/updating
    /// metadata for an existing block.
    pub fn attach(block: BlockHandle) -> BlockMeta {
        BlockMeta {
            lines: block.offset(constants::LINE_MARK_START),
            object_map: block.offset(constants::OBJECT_MAP_START),
        }
    }

    fn as_block_mark(&self) -> &u8 {
        // Use the last byte of the block because no object will occupy the line
        // associated with this: it's the mark bits.
        unsafe { self.lines.add(constants::LINE_COUNT - 1).as_ref() }
    }

    fn as_block_mark_mut(&mut self) -> &mut u8 {
        // Use the last byte of the block because no object will occupy the line
        // associated with this: it's the mark bits.
        unsafe { self.lines.add(constants::LINE_COUNT - 1).as_mut() }
    }

    fn as_line_mark(&self, line: usize) -> &u8 {
        debug_assert!(line < constants::LINE_COUNT);
        unsafe { self.lines.add(line).as_ref() }
    }

    fn as_line_mark_mut(&mut self, line: usize) -> &mut u8 {
        debug_assert!(line < constants::LINE_COUNT);
        unsafe { self.lines.add(line).as_mut() }
    }

    /// Check a line mark status
    pub fn is_line_marked(&self, index: usize) -> bool {
        *self.as_line_mark(index) == 1
    }

    /// Mark the indexed line
    pub fn mark_line(&mut self, index: usize) {
        *self.as_line_mark_mut(index) = 1;
    }

    /// Indicate the entire block as marked
    pub fn mark_block(&mut self) {
        *self.as_block_mark_mut() = 1
    }

    /// Check the block mark status
    pub fn is_block_marked(&self) -> bool {
        *self.as_block_mark() == 1
    }

    /// Reset all mark flags to unmarked.
    pub fn reset(&mut self) {
        unsafe {
            for i in 0..constants::LINE_COUNT {
                *self.lines.add(i).as_mut() = 0;
            }
            // Reset object map
            for i in 0..constants::OBJECT_MAP_SIZE {
                *self.object_map.add(i).as_mut() = 0;
            }
        }
    }

    /// Reset all mark flags for unoccupied lines
    /// - clear block mark bit
    /// - for unmarked lines, clear object map bits
    /// - for marked lines:
    ///   - clear line mark
    pub fn reset_unoccupied(&mut self) {
        unsafe {
            for i in 0..constants::LINE_COUNT {
                let line = self.lines.add(i).as_mut();
                if *line == 0 {
                    // clear the object map bits
                    let object_map_index = i * constants::OBJECT_MAP_BYTES_PER_LINE;
                    for o in 0..constants::OBJECT_MAP_BYTES_PER_LINE {
                        *self.object_map.add(object_map_index + o).as_mut() = 0;
                    }
                } else {
                    // clear the line bit
                    *line = 0;
                }
            }
        }
    }

    /// Mark an object allocation at the given byte offset within the block.
    /// The offset should be aligned to ALLOC_ALIGN_BYTES.
    pub fn mark_object(&mut self, offset: usize) {
        debug_assert!(offset < constants::ALLOC_UPPER_EXTENT);
        debug_assert!(offset & !constants::ALLOC_ALIGN_MASK == 0);

        let slot = offset / constants::ALLOC_ALIGN_BYTES;
        let byte_index = slot / 8;
        let bit_index = slot % 8;

        unsafe {
            let byte = self.object_map.add(byte_index).as_mut();
            *byte |= 1 << bit_index;
        }
    }

    /// Check if an object is marked at the given byte offset within the block.
    pub fn is_object_marked(&self, offset: usize) -> bool {
        debug_assert!(offset < constants::ALLOC_UPPER_EXTENT);

        let slot = offset / constants::ALLOC_ALIGN_BYTES;
        let byte_index = slot / 8;
        let bit_index = slot % 8;

        unsafe {
            let byte = *self.object_map.add(byte_index).as_ref();
            (byte & (1 << bit_index)) != 0
        }
    }

    /// Clear the object mark at the given byte offset within the block.
    pub fn clear_object(&mut self, offset: usize) {
        debug_assert!(offset < constants::BLOCK_CAPACITY);

        let slot = offset / constants::ALLOC_ALIGN_BYTES;
        let byte_index = slot / 8;
        let bit_index = slot % 8;

        unsafe {
            let byte = self.object_map.add(byte_index).as_mut();
            *byte &= !(1 << bit_index);
        }
    }

    /// Find the next marked object starting from the given offset (inclusive).
    /// Returns the offset of the next marked object, or None if no more objects are marked.
    pub fn find_next_object(&self, starting_offset: usize) -> Option<usize> {
        debug_assert!(starting_offset < constants::ALLOC_UPPER_EXTENT);

        let start_slot = starting_offset / constants::ALLOC_ALIGN_BYTES;

        for slot in start_slot..constants::OBJECT_MAP_SLOTS {
            let byte_index = slot / 8;
            let bit_index = slot % 8;

            unsafe {
                let byte = self.object_map.add(byte_index).as_ref();
                if (byte & (1 << bit_index)) != 0 {
                    return Some(slot * constants::ALLOC_ALIGN_BYTES);
                }
            }
        }

        None
    }

    // ANCHOR: DefFindNextHole
    /// When it comes to finding allocatable holes, we bump-allocate downward.
    pub fn find_next_available_hole(
        &self,
        starting_at: usize,
        alloc_size: usize,
    ) -> Option<(usize, usize)> {
        debug_assert!(starting_at < constants::ALLOC_UPPER_EXTENT);
        // The count of consecutive avaliable holes. Must take into account a conservatively marked
        // hole at the beginning of the sequence.
        let mut count = 0;
        let starting_line = starting_at / constants::LINE_SIZE;
        let lines_required = (alloc_size + constants::LINE_SIZE - 1) / constants::LINE_SIZE;
        // Counting down from the given search start index
        let mut end = starting_line;

        for index in (0..starting_line).rev() {
            let marked = unsafe { self.lines.add(index).as_ref() };

            if *marked == 0 {
                // count unmarked lines
                count += 1;

                if index == 0 && count >= lines_required {
                    let limit = index * constants::LINE_SIZE;
                    let cursor = end * constants::LINE_SIZE;
                    return Some((cursor, limit));
                }
            } else {
                // This block is marked
                if count > lines_required {
                    // But at least 2 previous blocks were not marked. Return the hole, considering the
                    // immediately preceding block as conservatively marked
                    let limit = (index + 2) * constants::LINE_SIZE;
                    let cursor = end * constants::LINE_SIZE;
                    return Some((cursor, limit));
                }

                // If this line is marked and we didn't return a new cursor/limit pair by now,
                // reset the hole search state
                count = 0;
                end = index;
            }
        }

        None
    }
    // ANCHOR_END: DefFindNextHole

    /// Count available spaces in the block, ignoring single holes that conservatively
    /// cannot be used.
    pub fn count_holes(&self) -> usize {
        let mut count = 0;
        let mut incr = 0;
        for index in (0..constants::LINE_COUNT).rev() {
            let marked = unsafe { *self.lines.add(index).as_ref() };
            // if the line hasn't been marked, it's a hole: count it
            if marked == 0 {
                incr += 1;
            } else {
                // if we reached a marked block and we have more than one hole,
                // save the hole count and reset counting
                if incr > 1 {
                    count += incr;
                    incr = 0;
                }
            }
        }
        // if we didn't reach any more marked blocks, add the remainder
        if incr > 1 {
            count += incr;
        }
        count
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use blockalloc::Block;

    #[test]
    fn test_find_next_hole() {
        // A set of marked lines with a couple holes.
        // The first hole should be seen as conservatively marked.
        // The second hole should be the one selected.
        let block = Block::new(constants::BLOCK_SIZE).unwrap();
        let handle = BlockHandle::new(&block);
        let mut meta = BlockMeta::_attach_and_reset(handle);

        meta.mark_line(0);
        meta.mark_line(1);
        meta.mark_line(2);
        meta.mark_line(4);
        meta.mark_line(10);

        // line 5 should be conservatively marked
        let expect = Some((10 * constants::LINE_SIZE, 6 * constants::LINE_SIZE));

        let got = meta.find_next_available_hole(10 * constants::LINE_SIZE, constants::LINE_SIZE);

        println!("test_find_next_hole got {got:?} expected {expect:?}");

        assert!(got == expect);
    }

    #[test]
    fn test_find_next_hole_at_line_zero() {
        // Should find the hole starting at the beginning of the block
        let block = Block::new(constants::BLOCK_SIZE).unwrap();
        let handle = BlockHandle::new(&block);
        let mut meta = BlockMeta::_attach_and_reset(handle);

        meta.mark_line(3);
        meta.mark_line(4);
        meta.mark_line(5);

        let expect = Some((3 * constants::LINE_SIZE, 0));

        let got = meta.find_next_available_hole(3 * constants::LINE_SIZE, constants::LINE_SIZE);

        println!("test_find_next_hole_at_line_zero got {got:?} expected {expect:?}");

        assert!(got == expect);
    }

    #[test]
    fn test_find_next_hole_at_block_end() {
        // The first half of the block is marked.
        // The second half of the block should be identified as a hole.
        let block = Block::new(constants::BLOCK_SIZE).unwrap();
        let handle = BlockHandle::new(&block);
        let mut meta = BlockMeta::_attach_and_reset(handle);

        let halfway = constants::LINE_COUNT / 2;

        for i in halfway..constants::LINE_COUNT {
            meta.mark_line(i);
        }

        // because halfway line should be conservatively marked
        let expect = Some((halfway * constants::LINE_SIZE, 0));

        let got = meta.find_next_available_hole(constants::BLOCK_CAPACITY, constants::LINE_SIZE);

        println!("test_find_next_hole_at_block_end got {got:?} expected {expect:?}");

        assert!(got == expect);
    }

    #[test]
    fn test_find_hole_all_conservatively_marked() {
        // Every other line is marked.
        // No hole should be found.
        let block = Block::new(constants::BLOCK_SIZE).unwrap();
        let handle = BlockHandle::new(&block);
        let mut meta = BlockMeta::_attach_and_reset(handle);

        for i in 0..constants::LINE_COUNT {
            if i % 2 == 0 {
                // there is no stable step function for range
                meta.mark_line(i);
            }
        }

        let got = meta.find_next_available_hole(constants::BLOCK_CAPACITY, constants::LINE_SIZE);

        println!("test_find_hole_all_conservatively_marked got {got:?} expected None");
        assert!(got.is_none());
    }

    #[test]
    fn test_find_entire_block() {
        // No marked lines. Entire block is available.
        let block = Block::new(constants::BLOCK_SIZE).unwrap();
        let handle = BlockHandle::new(&block);
        let meta = BlockMeta::_attach_and_reset(handle);

        let expect = Some((constants::BLOCK_CAPACITY, 0));
        let got = meta.find_next_available_hole(constants::BLOCK_CAPACITY, constants::LINE_SIZE);

        println!("test_find_entire_block got {got:?} expected {expect:?}");

        assert!(got == expect);
    }

    #[test]
    fn test_object_map_mark_and_check() {
        // Test marking and checking individual object slots
        let block = Block::new(constants::BLOCK_SIZE).unwrap();
        let handle = BlockHandle::new(&block);
        let mut meta = BlockMeta::_attach_and_reset(handle);

        // Initially, no objects should be marked
        assert!(!meta.is_object_marked(0));
        assert!(!meta.is_object_marked(constants::ALLOC_ALIGN_BYTES));
        assert!(!meta.is_object_marked(constants::ALLOC_ALIGN_BYTES * 2));

        // Mark some objects
        meta.mark_object(0);
        meta.mark_object(constants::ALLOC_ALIGN_BYTES * 5);
        meta.mark_object(constants::ALLOC_ALIGN_BYTES * 100);

        // Check marked objects
        assert!(meta.is_object_marked(0));
        assert!(meta.is_object_marked(constants::ALLOC_ALIGN_BYTES * 5));
        assert!(meta.is_object_marked(constants::ALLOC_ALIGN_BYTES * 100));

        // Check unmarked objects
        assert!(!meta.is_object_marked(constants::ALLOC_ALIGN_BYTES));
        assert!(!meta.is_object_marked(constants::ALLOC_ALIGN_BYTES * 2));
        assert!(!meta.is_object_marked(constants::ALLOC_ALIGN_BYTES * 99));
    }

    #[test]
    fn test_object_map_clear() {
        // Test clearing marked objects
        let block = Block::new(constants::BLOCK_SIZE).unwrap();
        let handle = BlockHandle::new(&block);
        let mut meta = BlockMeta::_attach_and_reset(handle);

        let offset = constants::ALLOC_ALIGN_BYTES * 10;

        // Mark an object
        meta.mark_object(offset);
        assert!(meta.is_object_marked(offset));

        // Clear it
        meta.clear_object(offset);
        assert!(!meta.is_object_marked(offset));
    }

    #[test]
    fn test_object_map_find_next() {
        // Test finding marked objects
        let block = Block::new(constants::BLOCK_SIZE).unwrap();
        let handle = BlockHandle::new(&block);
        let mut meta = BlockMeta::_attach_and_reset(handle);

        // Mark objects at various positions
        meta.mark_object(constants::ALLOC_ALIGN_BYTES * 5);
        meta.mark_object(constants::ALLOC_ALIGN_BYTES * 10);
        meta.mark_object(constants::ALLOC_ALIGN_BYTES * 50);

        // Find from the beginning
        let first = meta.find_next_object(0);
        assert_eq!(first, Some(constants::ALLOC_ALIGN_BYTES * 5));

        // Find from after the first
        let second = meta.find_next_object(constants::ALLOC_ALIGN_BYTES * 6);
        assert_eq!(second, Some(constants::ALLOC_ALIGN_BYTES * 10));

        // Find from after the second
        let third = meta.find_next_object(constants::ALLOC_ALIGN_BYTES * 11);
        assert_eq!(third, Some(constants::ALLOC_ALIGN_BYTES * 50));

        // Find from after all marked objects
        let none = meta.find_next_object(constants::ALLOC_ALIGN_BYTES * 51);
        assert_eq!(none, None);
    }

    #[test]
    fn test_object_map_reset() {
        // Test that reset clears the object map
        let block = Block::new(constants::BLOCK_SIZE).unwrap();
        let handle = BlockHandle::new(&block);
        let mut meta = BlockMeta::_attach_and_reset(handle);

        // Mark several objects
        for i in 0..10 {
            meta.mark_object(constants::ALLOC_ALIGN_BYTES * i);
        }

        // Verify they're marked
        for i in 0..10 {
            assert!(meta.is_object_marked(constants::ALLOC_ALIGN_BYTES * i));
        }

        // Reset
        meta.reset();

        // Verify they're all cleared
        for i in 0..10 {
            assert!(!meta.is_object_marked(constants::ALLOC_ALIGN_BYTES * i));
        }

        // Verify find_next_object returns None
        assert_eq!(meta.find_next_object(0), None);
    }

    #[test]
    fn test_object_map_dense_marking() {
        // Test marking many consecutive objects
        let block = Block::new(constants::BLOCK_SIZE).unwrap();
        let handle = BlockHandle::new(&block);
        let mut meta = BlockMeta::_attach_and_reset(handle);

        let num_objects = 100;

        // Mark consecutive objects
        for i in 0..num_objects {
            meta.mark_object(constants::ALLOC_ALIGN_BYTES * i);
        }

        // Verify all are marked
        for i in 0..num_objects {
            assert!(meta.is_object_marked(constants::ALLOC_ALIGN_BYTES * i));
        }

        // Verify we can find them all
        let mut current_offset = 0;
        let mut found_count = 0;
        while let Some(offset) = meta.find_next_object(current_offset) {
            assert_eq!(offset, constants::ALLOC_ALIGN_BYTES * found_count);
            found_count += 1;
            current_offset = offset + constants::ALLOC_ALIGN_BYTES;
        }
        assert_eq!(found_count, num_objects);
    }

    #[test]
    fn test_attach_preserves_meta_and_reset_works() {
        // Ensure that attaching to an existing block does not reset metadata and
        // that mutations via an attached meta are visible to the original meta.
        let block = Block::new(constants::BLOCK_SIZE).unwrap();
        let handle = BlockHandle::new(&block);
        let mut meta1 = handle.get_meta();
        meta1.reset();

        meta1.mark_line(2);
        meta1.mark_object(constants::ALLOC_ALIGN_BYTES * 7);

        // Attach to the same block without resetting
        let mut meta2 = BlockMeta::attach(handle);

        // Attached meta should see the marked object
        assert!(meta2.is_object_marked(constants::ALLOC_ALIGN_BYTES * 7));

        // Mutating with attached meta should affect the original meta
        meta2.mark_line(8);
        assert_eq!(*meta1.as_line_mark_mut(8), 1);

        // Reset via attached meta clears both line and object map
        meta2.reset();
        assert_eq!(meta1.find_next_object(0), None);
        assert_eq!(
            meta1.find_next_available_hole(constants::BLOCK_CAPACITY, constants::LINE_SIZE),
            Some((constants::BLOCK_CAPACITY, 0))
        );
    }

    #[test]
    fn test_mark_block_sets_last_line() {
        // mark_block should set the last line byte in the line marks region
        let block = Block::new(constants::BLOCK_SIZE).unwrap();
        let handle = BlockHandle::new(&block);
        let mut meta = BlockMeta::_attach_and_reset(handle);

        meta.mark_block();

        let last_mark = unsafe {
            *block
                .as_ptr()
                .add(constants::LINE_MARK_START + constants::LINE_COUNT - 1)
                .as_ref()
        };
        assert_eq!(last_mark, 1);
    }

    #[test]
    fn test_reset_clears_line_marks() {
        // Reset should clear marked lines as well as object map
        let block = Block::new(constants::BLOCK_SIZE).unwrap();
        let handle = BlockHandle::new(&block);
        let mut meta = BlockMeta::_attach_and_reset(handle);

        meta.mark_line(0);
        meta.mark_line(10);

        // Now reset
        meta.reset();

        // Entire block should be available again
        assert_eq!(
            meta.find_next_available_hole(constants::BLOCK_CAPACITY, constants::LINE_SIZE),
            Some((constants::BLOCK_CAPACITY, 0))
        );
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic]
    fn test_mark_object_unaligned_panics() {
        // mark_object should assert on unaligned offsets (debug build)
        let block = Block::new(constants::BLOCK_SIZE).unwrap();
        let handle = BlockHandle::new(&block);
        let mut meta = BlockMeta::_attach_and_reset(handle);

        // Unaligned offset should trigger debug_assert
        meta.mark_object(constants::ALLOC_ALIGN_BYTES - 1);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic]
    fn test_clear_object_out_of_bounds_panics() {
        // clear_object asserts if offset is outside block capacity
        let block = Block::new(constants::BLOCK_SIZE).unwrap();
        let handle = BlockHandle::new(&block);
        let mut meta = BlockMeta::_attach_and_reset(handle);

        // offset equal to BLOCK_CAPACITY should be out-of-bounds
        meta.clear_object(constants::BLOCK_CAPACITY);
    }

    #[test]
    fn test_is_object_marked_unaligned() {
        // is_object_marked should report the slot as marked even if the offset
        // passed is not aligned (it divides by ALLOC_ALIGN_BYTES).
        let block = Block::new(constants::BLOCK_SIZE).unwrap();
        let handle = BlockHandle::new(&block);
        let mut meta = BlockMeta::_attach_and_reset(handle);

        let base = constants::ALLOC_ALIGN_BYTES * 3;
        meta.mark_object(base);

        // Non-aligned check should still report the object as marked
        assert!(meta.is_object_marked(base + 1));
    }

    #[test]
    fn test_find_next_object_with_unaligned_start() {
        // find_next_object should accept an unaligned starting offset
        let block = Block::new(constants::BLOCK_SIZE).unwrap();
        let handle = BlockHandle::new(&block);
        let mut meta = BlockMeta::_attach_and_reset(handle);

        meta.mark_object(constants::ALLOC_ALIGN_BYTES * 5);

        // Starting at an unaligned offset should still find the object at the correct slot
        let got = meta.find_next_object(constants::ALLOC_ALIGN_BYTES * 5 + 1);
        assert_eq!(got, Some(constants::ALLOC_ALIGN_BYTES * 5));
    }

    #[test]
    fn test_find_next_hole_requires_more_than_lines_required() {
        // This test constructs a situation where an initial marked line is
        // encountered with count == lines_required (so the block should not be
        // returned), and a subsequent larger run results in a proper hole.
        let block = Block::new(constants::BLOCK_SIZE).unwrap();
        let handle = BlockHandle::new(&block);
        let mut meta = BlockMeta::_attach_and_reset(handle);

        let starting_line = 10;
        let starting_at = starting_line * constants::LINE_SIZE;
        let lines_required = 2;
        let alloc_size = lines_required * constants::LINE_SIZE;

        // Mark line 7 and 3 so that the first encountered marked line (7) is
        // reached when the preceding unmarked count exactly equals lines_required,
        // and the second marked line (3) will yield the actual hole.
        meta.mark_line(7);
        meta.mark_line(3);

        let expect = Some((7 * constants::LINE_SIZE, 5 * constants::LINE_SIZE));
        let got = meta.find_next_available_hole(starting_at, alloc_size);

        assert_eq!(got, expect);
    }
}
