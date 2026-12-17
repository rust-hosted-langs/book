use std::cell::{Cell, UnsafeCell};
use std::collections::HashMap;
use std::marker::PhantomData;
use std::mem::size_of;
use std::ptr::{NonNull, write};
use std::slice::from_raw_parts_mut;

use crate::HeapError;
use crate::allocator::{
    AllocError, AllocHeader, AllocObject, AllocRaw, ArraySize, Mark, SizeClass, TraceVisitor,
};
use crate::bumpblock::BlockBumpPtr;
use crate::constants;
use crate::histogram::Histogram;
use crate::rawptr::RawPtr;
use crate::stack::SystemStackInfo;
use crate::types::BlockHandle;

use blockalloc::{Block, BlockError, BlockPtr};

impl From<BlockError> for AllocError {
    fn from(error: BlockError) -> AllocError {
        match error {
            BlockError::BadRequest => AllocError::BadRequest,
            BlockError::OOM => AllocError::OOM,
        }
    }
}

/// A list of blocks as the current block being allocated into and a list
/// of full blocks
// TODO:
//  - large objects
// ANCHOR: DefBlockList
struct BlockList {
    head: Option<BlockBumpPtr>,
    overflow: Option<BlockBumpPtr>,
    empty_blocks: Vec<usize>,
    all_blocks: HashMap<usize, Block>,
    histogram: Histogram,
}
// ANCHOR_END: DefBlockList

impl BlockList {
    fn new() -> BlockList {
        BlockList {
            head: None,
            overflow: None,
            empty_blocks: Vec::new(),
            all_blocks: HashMap::new(),
            histogram: Histogram::new(),
        }
    }

    // Allocate a block and add it to the storage bank
    fn get_new_block(&mut self) -> Result<BlockBumpPtr, AllocError> {
        let block = Block::new(constants::BLOCK_SIZE)?;
        let handle = BlockHandle::new(&block);
        let cursor = handle.new_bumpcursor();
        self.all_blocks.insert(block.addr(), block);
        Ok(cursor)
    }

    // Get an empty block, falling back to allocating a new block if there are no
    // empty blocks
    fn pop_empty_block(&mut self) -> Result<BlockBumpPtr, AllocError> {
        if let Some(block_base) = self.empty_blocks.pop() {
            if let Some(block) = self.all_blocks.get(&block_base) {
                let handle = BlockHandle::new(block);
                return Ok(handle.new_bumpcursor());
            }
        }

        // fall back on allocator
        self.get_new_block()
    }

    // Get a recycled block, falling back to the empty block list if no suitable
    // block exists
    fn pop_recycled_block(&mut self) -> Result<BlockBumpPtr, AllocError> {
        if let Some(block_base) = self.histogram.pop_next_recycleable() {
            if let Some(block) = self.all_blocks.get(&block_base) {
                let handle = BlockHandle::new(block);
                return Ok(handle.new_bumpcursor());
            }
        }

        self.pop_empty_block()
    }

    /// Manage empty blocks and recycling blocks
    fn manage_blocks(&mut self) -> Result<(), AllocError> {
        // generate histogram
        for (block_addr, block) in self.all_blocks.iter() {
            let handle = BlockHandle::new(block);
            let meta = handle.get_meta();
            let holes = meta.count_holes();
            self.histogram.push_block(holes, *block_addr);
        }

        // parse histogram:
        //  - move empty blocks to empty_blocks list and reset them to an empty state
        for block_addr in self.histogram.drain_empty_blocks() {
            if !self.empty_blocks.contains(&block_addr) {
                self.empty_blocks.push(block_addr);
                // Empty blocks: clear object map.
                // lines etc shouldn't need to be cleared since this is an empty block
                self.all_blocks.entry(block_addr).and_modify(|block| {
                    // reset block metadata via `new()`, resetting the block to
                    // new block state
                    let handle = BlockHandle::new(block);
                    let mut meta = handle.get_meta();
                    meta.reset();
                });
            }
        }

        // check empty block count, release surplus or claim additional
        let empty_count = self.empty_blocks.len();
        if empty_count > constants::BLOCKS_KEEP_EMPTY_COUNT {
            let take = empty_count - constants::BLOCKS_KEEP_EMPTY_COUNT;
            self.empty_blocks.drain(0..take).for_each(|block_ptr| {
                // will drop the Block
                self.all_blocks.remove(&block_ptr);
            });
        } else if empty_count < constants::BLOCKS_KEEP_EMPTY_COUNT {
            let additional = constants::BLOCKS_KEEP_EMPTY_COUNT - empty_count;
            for _ in 0..additional {
                let block = Block::new(constants::BLOCK_SIZE)?;
                let block_ptr = block.addr();
                self.all_blocks.insert(block_ptr, block);
                self.empty_blocks.push(block_ptr);
            }
        }

        Ok(())
    }

    /// Reset all block state:
    /// - holes histogram
    /// - block, line, object mark bits
    fn reset_block_gc_state(&mut self) {
        // 1. Reset the histogram
        self.histogram.clear();

        // Empty blocks: clear object map.
        // lines etc shouldn't need to be cleared since this is an empty block
        for block_ptr in self.empty_blocks.iter() {
            self.all_blocks.entry(*block_ptr).and_modify(|block| {
                let handle = BlockHandle::new(block);
                let mut meta = handle.get_meta();
                meta.reset();
            });
        }

        // All blocks:
        // - clear object map for unoccupied lines
        // - clear line mark bits
        // - clear block mark bit
        for block in self.all_blocks.values() {
            let handle = BlockHandle::new(block);
            let mut meta = handle.get_meta();
            meta.reset_unoccupied();
        }
    }

    /// Allocate a space for a medium object into an overflow block
    // ANCHOR: DefOverflowAlloc
    fn find_overflow_space(
        &mut self,
        header_size: usize,
        alloc_size: usize,
    ) -> Result<BlockPtr, AllocError> {
        assert!(alloc_size <= constants::BLOCK_CAPACITY);

        // Take the current overflow block out so we can borrow `self` again
        // below without a conflict (the old `ref mut overflow` kept a borrow
        // of `self` alive across the `pop_empty_block` call).
        let mut overflow = match self.overflow.take() {
            // We already have an overflow block to try to use...
            Some(overflow) => overflow,

            // We have no blocks to work with yet so make one
            None => {
                let mut overflow = self.pop_empty_block()?;

                // earlier check for object size < block size should
                // mean we dont fail this expectation
                let space = overflow
                    .inner_alloc(alloc_size)
                    .expect("We expected this object to fit!");
                overflow.mark_object_map(header_size, space);

                self.overflow = Some(overflow);

                return Ok(space);
            }
        };

        let space = match overflow.inner_alloc(alloc_size) {
            // the block has a suitable hole
            Some(space) => {
                overflow.mark_object_map(header_size, space);
                space
            }

            // the block does not have a suitable hole
            None => {
                let new_overflow = self.pop_empty_block()?;
                overflow = new_overflow;

                let space = overflow.inner_alloc(alloc_size).expect("Unexpected error!");
                overflow.mark_object_map(header_size, space);
                space
            }
        };

        self.overflow = Some(overflow);
        Ok(space)
    }
    // ANCHOR_END: DefOverflowAlloc

    /// Find a space for a small, medium or large object
    /// TODO: large object space
    fn alloc_space(
        &mut self,
        alloc_size: usize,
        header_size: usize,
        size_class: SizeClass,
    ) -> Result<BlockPtr, AllocError> {
        // TODO handle large objects
        if size_class == SizeClass::Large {
            // simply fail for objects larger than the block size
            return Err(AllocError::BadRequest);
        }

        let mut head = match self.head.take() {
            Some(head) => head,
            None => self.pop_recycled_block()?,
        };

        if size_class == SizeClass::Medium && alloc_size > head.current_hole_size() {
            let space = self.find_overflow_space(header_size, alloc_size)?;
            head.mark_object_map(header_size, space);
            self.head = Some(head);
            return Ok(space);
        }

        if let Some(space) = head.inner_alloc(alloc_size) {
            head.mark_object_map(header_size, space);
            self.head = Some(head);
            return Ok(space);
        } else {
            head = self.pop_recycled_block()?;
            let space = head.inner_alloc(alloc_size).unwrap();
            head.mark_object_map(header_size, space);
            self.head = Some(head);
            return Ok(space);
        }
    }

    /// Using best effort logic, estimate if a pointer is a valid heap pointer.
    ///
    /// 1. Masking the pointer to get a potential block base, check that the
    ///    base exists in the block list
    /// 2. Masking the pointer to get a potential block offset, check that the
    ///    offset is marked in the block's object map
    #[inline(always)]
    fn is_conservatively_a_ptr(&self, ptr: usize) -> Option<usize> {
        let block_base = ptr & constants::BLOCK_PTR_MASK;

        if let Some(ref block) = self.all_blocks.get(&block_base) {
            let block_offset = ptr & !constants::BLOCK_PTR_MASK;
            let handle = BlockHandle::new(block);
            let meta = handle.get_meta();
            if block_offset < constants::ALLOC_UPPER_EXTENT && meta.is_object_marked(block_offset) {
                return Some(ptr);
            }
        }
        None
    }

    /// This function takes care of marking block object line attributes
    ///
    /// Safety:
    /// Assumes that the provided address is a valid object in a valid block. That's
    /// obviously a leap, so this is unsafe.
    unsafe fn mark(&self, addr: usize) {
        let block_base = NonNull::new((addr & constants::BLOCK_PTR_MASK) as *mut u8)
            .expect("Resolved block base from pointer: should not be null!");
        let handle = unsafe { BlockHandle::new_without_providence(block_base) };
        let mut block_meta = handle.get_meta();

        // 1. mark the line
        let ptr_offset = addr & !constants::BLOCK_PTR_MASK;
        block_meta.mark_line(ptr_offset / constants::LINE_SIZE);

        // 2. mark the block
        block_meta.mark_block();
    }
}

/// Internal heap information for monitoring.
#[allow(dead_code)]
pub struct HeapInfo {
    blocks: Vec<usize>,
    block_size: usize,
    block_capacity: usize,
    block_line_offset: usize,
    block_line_count: usize,
    block_line_size: usize,
    block_object_map_offset: usize,
    block_object_map_size: usize,
    block_object_map_byes_per_line: usize,
}

/// A type that implements `AllocRaw` to provide a low-level heap interface.
/// Does not allocate internally on initialization.
// ANCHOR: DefStickyImmixHeap
pub struct ImmixConsHeap<H> {
    blocks: UnsafeCell<BlockList>,
    stack: SystemStackInfo,
    mark_color: Cell<Mark>,
    _header_type: PhantomData<*const H>,
}
// ANCHOR_END: DefStickyImmixHeap

impl<H: AllocHeader> ImmixConsHeap<H> {
    pub fn new() -> ImmixConsHeap<H> {
        ImmixConsHeap {
            blocks: UnsafeCell::new(BlockList::new()),
            stack: SystemStackInfo::new(),
            mark_color: Cell::new(Mark::White),
            _header_type: PhantomData,
        }
    }

    /// Find a space for a small, medium or large object
    fn alloc_space(
        &self,
        alloc_size: usize,
        header_size: usize,
        size_class: SizeClass,
    ) -> Result<BlockPtr, AllocError> {
        let blocks = unsafe { &mut *self.blocks.get() };
        blocks.alloc_space(alloc_size, header_size, size_class)
    }

    /// This function takes care of marking block attributes
    ///
    /// Safety:
    /// Assumes that the provided pointer is a valid object in a valid block
    ///
    /// Returns true if the object was already marked; otherwise false if it
    /// was never seen in the current mark iteration.
    unsafe fn mark(blocks: &BlockList, ptr: usize, color: Mark) -> bool {
        // 1. mark the object
        let header_ptr = Self::get_header(RawPtr::new(ptr as *mut ()));
        unsafe {
            let header = header_ptr.as_ref();
            if header.mark_is(color) {
                return true;
            }
            header.mark(color);

            blocks.mark(ptr);
        }

        false
    }

    /// Return information about the heap instance that is useful for debugging
    #[allow(unused)]
    pub fn heap_info(&self) -> HeapInfo {
        let blocks = unsafe { &mut *self.blocks.get() };
        let block_addrs = blocks.all_blocks.keys().map(|p| *p).collect();
        HeapInfo {
            blocks: block_addrs,
            block_size: constants::BLOCK_SIZE,
            block_capacity: constants::BLOCK_CAPACITY,
            block_line_offset: constants::LINE_MARK_START,
            block_line_count: constants::LINE_COUNT,
            block_line_size: constants::LINE_SIZE,
            block_object_map_offset: constants::OBJECT_MAP_START,
            block_object_map_size: constants::OBJECT_MAP_SIZE,
            block_object_map_byes_per_line: constants::OBJECT_MAP_BYTES_PER_LINE,
        }
    }

    /// Run a pass across the heap by traversing the object map for each
    /// block. Does sanity checking on object headers and objects.
    ///
    /// The visitor must take RawPtr<> pointers to the header and the
    /// object. The visitor may validate the header and object content.
    ///
    /// If `check_marked` is true, the mark bits will also be checked.
    /// This isn't always appropriate, usually only immediately after
    /// a full gc.
    pub fn verify_heap<F>(&self, visitor: F, check_marked: bool) -> Result<(), HeapError>
    where
        F: Fn(RawPtr<H>, RawPtr<()>) -> Result<(), HeapError>,
    {
        let blocks = unsafe { &mut *self.blocks.get() };

        // The gc fn always flips this value on completion
        let marked_color = if self.mark_color.get() == Mark::White {
            Mark::Black
        } else {
            Mark::White
        };

        for block in blocks.all_blocks.values() {
            let handle = BlockHandle::new(block);
            let meta = handle.get_meta();

            let mut block_should_be_marked = false;

            let mut next_object_offset = meta.find_next_object(0);
            while let Some(object_offset) = next_object_offset {
                let ptr = block.addr() + object_offset;
                let header_raw = Self::get_header(RawPtr::new(ptr as *mut ()));
                let object_raw = Self::get_object(header_raw);

                visitor(header_raw, object_raw)?;

                if check_marked {
                    unsafe {
                        assert!(header_raw.as_ref().mark_is(marked_color));
                    }
                }

                block_should_be_marked = true;

                next_object_offset =
                    meta.find_next_object(object_offset + constants::ALLOC_ALIGN_BYTES);
            }

            if check_marked && block_should_be_marked {
                assert!(meta.is_block_marked());
            }
        }
        Ok(())
    }

    /// This function exists only for debug usage. Providing precise
    /// roots rather than conservative scanning allows for unambiguously
    /// predictable collector behavior.
    #[allow(unused)]
    pub fn gc_with_roots<V: TraceVisitor>(
        &self,
        roots: &Vec<usize>,
        tracer: &mut V,
    ) -> Result<(), AllocError> {
        let blocks = unsafe { &mut *self.blocks.get() };

        let mark_color = self.mark_color.get();

        for ptr in roots.iter() {
            if !unsafe { Self::mark(blocks, *ptr, mark_color) } {
                tracer.visit(RawPtr::new(*ptr as *const ()));
            }
        }

        while let Some(object) = tracer.pop() {
            if !unsafe { Self::mark(blocks, object.addr(), mark_color) } {
                tracer.visit(object);
            }
        }

        blocks.manage_blocks()?;

        blocks.reset_block_gc_state();
        if mark_color == Mark::White {
            self.mark_color.set(Mark::Black);
        } else {
            self.mark_color.set(Mark::White);
        }

        Ok(())
    }
}

impl<H: AllocHeader> AllocRaw for ImmixConsHeap<H> {
    type Header = H;

    /// Allocate space for object `T`, creating an header for it and writing the object
    /// and the header into the space
    // ANCHOR: DefAlloc
    fn alloc<T>(&self, object: T) -> Result<RawPtr<T>, AllocError>
    where
        T: AllocObject<<Self::Header as AllocHeader>::TypeId>,
    {
        // calculate the total size of the object and it's header
        let header_size = Self::Header::header_size();
        let object_size = size_of::<T>();
        let total_size = header_size + object_size;

        // round the size to the next word boundary to keep objects aligned and get the size class
        let size_class = SizeClass::get_for_size(total_size)?;

        // attempt to allocate enough space for the header and the object
        let space = self.alloc_space(total_size, header_size, size_class)?;

        // instantiate an object header for type T, setting the mark bit to "allocated"
        let header = Self::Header::new::<T>(object_size as ArraySize, size_class, Mark::Allocated);

        // write the header into the front of the allocated space
        let object_space = unsafe {
            write(space.as_ptr() as *mut Self::Header, header);
            // write the object into the allocated space after the header
            let object_space = space.add(header_size);
            write(object_space.as_ptr() as *mut T, object);
            object_space
        };

        // return a pointer to the object in the allocated space
        Ok(RawPtr::from_nonnull(object_space.cast::<T>()))
    }
    // ANCHOR_END: DefAlloc

    /// Allocate space for an array, creating an header for it, writing the header into the space
    /// and returning a pointer to the array space
    // ANCHOR: DefAllocArray
    fn alloc_array(&self, size_bytes: ArraySize) -> Result<RawPtr<u8>, AllocError> {
        // calculate the total size of the array and its header
        let header_size = Self::Header::header_size();
        let total_size = header_size + size_bytes as usize;

        // round the size to the next word boundary to keep objects aligned and get the size class
        let size_class = SizeClass::get_for_size(total_size)?;

        // attempt to allocate enough space for the header and the array
        let space = self.alloc_space(total_size, header_size, size_class)?;

        // instantiate an object header for an array, setting the mark bit to "allocated"
        let header = Self::Header::new_array(size_bytes, size_class, Mark::Allocated);

        // write the header into the front of the allocated space
        let array_space = unsafe {
            write(space.as_ptr() as *mut Self::Header, header);

            // calculate where the array will begin after the padded header
            let array_space = space.add(header_size);

            // Initialize array to zero
            let array = from_raw_parts_mut(array_space.as_ptr(), size_bytes as usize);
            for byte in array {
                *byte = 0;
            }

            array_space
        };

        Ok(RawPtr::from_nonnull(array_space))
    }
    // ANCHOR_END: DefAllocArray

    /// Return the object header for a given object pointer
    // ANCHOR: DefGetHeader
    fn get_header(object: RawPtr<()>) -> RawPtr<Self::Header> {
        let padded_header = Self::Header::header_size();
        unsafe {
            let header_ptr = (object.as_ptr() as *const u8).sub(padded_header) as *mut Self::Header;
            RawPtr::new(header_ptr)
        }
    }
    // ANCHOR_END: DefGetHeader

    /// Return the object from it's header address
    // ANCHOR: DefGetObject
    fn get_object(header: RawPtr<Self::Header>) -> RawPtr<()> {
        let padded_header = Self::Header::header_size();
        unsafe {
            let obj_ptr = (header.as_ptr() as *const u8).add(padded_header) as *mut ();
            RawPtr::new(obj_ptr)
        }
    }
    // ANCHOR_END: DefGetObject

    /// Run a garbage collection iteration
    fn gc<V: TraceVisitor>(&self, tracer: &mut V) -> Result<(), AllocError> {
        let blocks = unsafe { &mut *self.blocks.get() };

        let mark_color = self.mark_color.get();

        // 1. stack scan for things that could be pointers into the heap
        let mut stack_scan = Vec::new();
        self.stack.scan(&mut stack_scan, |ptr| {
            blocks.is_conservatively_a_ptr(ptr & Self::Header::TAG_MASK)
        });

        // 2. trace
        // 2.1 trace the stack scan
        for ptr in stack_scan.iter() {
            if !unsafe { Self::mark(blocks, *ptr, mark_color) } {
                tracer.visit(RawPtr::new(*ptr as *const ()));
            }
        }

        // 2.2 trace the heap
        while let Some(object) = tracer.pop() {
            if !unsafe { Self::mark(blocks, object.addr(), mark_color) } {
                tracer.visit(object);
            }
        }

        // 3. recycle, drop, allocate blocks
        blocks.manage_blocks()?;

        // 4. reset line and block mark bits; flip color
        blocks.reset_block_gc_state();
        if mark_color == Mark::White {
            self.mark_color.set(Mark::Black);
        } else {
            self.mark_color.set(Mark::White);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::HeapTracer;
    use crate::allocator::{AllocObject, AllocRaw, AllocTypeId, Mark, SizeClass, TraceVisitor};
    use std::cell::Cell;
    use std::num::NonZero;
    use std::slice::from_raw_parts;

    struct TestHeader {
        size_class: SizeClass,
        mark: Cell<Mark>,
        type_id: TestTypeId,
        size_bytes: u32,
    }

    #[derive(PartialEq, Copy, Clone)]
    enum TestTypeId {
        Array,
        Biggish,
        List,
        Stringish,
        Usizeish,
    }

    impl AllocTypeId for TestTypeId {}

    impl AllocHeader for TestHeader {
        type TypeId = TestTypeId;

        fn new<O: AllocObject<Self::TypeId>>(size: u32, size_class: SizeClass, mark: Mark) -> Self {
            TestHeader {
                size_class: size_class,
                mark: Cell::new(mark),
                type_id: O::TYPE_ID,
                size_bytes: size,
            }
        }

        fn new_array(size: u32, size_class: SizeClass, mark: Mark) -> Self {
            TestHeader {
                size_class: size_class,
                mark: Cell::new(mark),
                type_id: TestTypeId::Array,
                size_bytes: size,
            }
        }

        fn mark(&self, value: Mark) {
            self.mark.set(value)
        }

        fn mark_is(&self, value: Mark) -> bool {
            self.mark.get() == value
        }

        fn size_class(&self) -> SizeClass {
            self.size_class
        }

        fn size(&self) -> u32 {
            self.size_bytes
        }

        fn type_id(&self) -> TestTypeId {
            self.type_id
        }
    }

    struct Big {
        _huge: [u8; constants::BLOCK_SIZE + 1],
    }

    impl Big {
        fn make() -> Big {
            Big {
                _huge: [0u8; constants::BLOCK_SIZE + 1],
            }
        }
    }

    struct List {
        next: Option<RawPtr<List>>,
        value: u8,
    }

    impl List {
        fn new(value: u8, next: RawPtr<List>) -> List {
            List {
                next: Some(next),
                value,
            }
        }

        fn tail(value: u8) -> List {
            List { next: None, value }
        }

        fn trace<V: TraceVisitor>(&self, v: &mut V) {
            if let Some(next) = self.next {
                v.visit(next.as_untyped());
            }
        }
    }

    impl AllocObject<TestTypeId> for List {
        const TYPE_ID: TestTypeId = TestTypeId::List;
    }

    impl AllocObject<TestTypeId> for Big {
        const TYPE_ID: TestTypeId = TestTypeId::Biggish;
    }

    impl AllocObject<TestTypeId> for String {
        const TYPE_ID: TestTypeId = TestTypeId::Stringish;
    }

    impl AllocObject<TestTypeId> for usize {
        const TYPE_ID: TestTypeId = TestTypeId::Usizeish;
    }

    struct TraceProxy {
        tracer: HeapTracer,
    }

    impl TraceProxy {
        fn new() -> TraceProxy {
            TraceProxy {
                tracer: HeapTracer::new(),
            }
        }
    }

    impl TraceVisitor for TraceProxy {
        fn visit(&mut self, object: RawPtr<()>) {
            let header = ImmixConsHeap::<TestHeader>::get_header(object);
            let header = unsafe { header.as_ref() };

            // Every type that is traced must be implemented here
            match header.type_id {
                TestTypeId::Array => unimplemented!(),
                TestTypeId::Biggish => unimplemented!(),
                TestTypeId::List => {
                    let list = object.cast::<List>();
                    if let Some(next) = unsafe { list.as_ref().next } {
                        self.tracer.visit(next.as_untyped());
                    }
                }
                TestTypeId::Stringish => unimplemented!(),
                TestTypeId::Usizeish => unimplemented!(),
            }
            self.tracer.visit(object);
        }

        fn pop(&mut self) -> Option<RawPtr<()>> {
            self.tracer.pop()
        }
    }

    #[test]
    fn test_memory() {
        let mem = ImmixConsHeap::<TestHeader>::new();

        match mem.alloc(String::from("foo")) {
            Ok(s) => {
                let orig = unsafe { s.as_ref() };
                assert!(*orig == String::from("foo"));
            }

            Err(_) => panic!("Allocation failed"),
        }
    }

    #[test]
    fn test_too_big() {
        let mem = ImmixConsHeap::<TestHeader>::new();
        assert!(mem.alloc(Big::make()) == Err(AllocError::BadRequest));
    }

    #[test]
    fn test_many_obs() {
        let mem = ImmixConsHeap::<TestHeader>::new();

        let mut obs = Vec::new();

        // allocate a sequence of numbers
        for i in 0..(constants::BLOCK_SIZE * 3) {
            match mem.alloc(i) {
                Err(_) => panic!("Allocation failed unexpectedly"),
                Ok(ptr) => obs.push(ptr),
            }
        }

        // check that all values of allocated words match the original
        // numbers written, that no heap corruption occurred
        for (i, ob) in obs.iter().enumerate() {
            assert!(i == unsafe { *ob.as_ref() })
        }
    }

    #[test]
    fn test_array() {
        let mem = ImmixConsHeap::<TestHeader>::new();

        let size = 2048;

        match mem.alloc_array(size) {
            Err(_) => panic!("Array allocation failed unexpectedly"),

            Ok(ptr) => {
                // Validate that array is zero initialized all the way through
                let ptr = ptr.as_ptr();

                let array = unsafe { from_raw_parts(ptr, size as usize) };

                for byte in array {
                    assert!(*byte == 0);
                }
            }
        }
    }

    #[test]
    fn test_alignment() {
        let mem = ImmixConsHeap::<TestHeader>::new();

        match mem.alloc(String::from("foo")) {
            Ok(s) => {
                let untyped_ptr = s.as_untyped();
                let header_ptr = ImmixConsHeap::<TestHeader>::get_header(untyped_ptr);
                let header_addr = header_ptr.as_ptr() as usize;
                let obj_addr = untyped_ptr.as_ptr() as usize;

                assert!(header_addr & (constants::ALLOC_ALIGN_BYTES - 1) == 0);
                assert!(obj_addr & (constants::ALLOC_ALIGN_BYTES - 1) == 0);

                let obj_from_header = ImmixConsHeap::<TestHeader>::get_object(header_ptr);
                assert!(obj_from_header.as_ptr() as usize == obj_addr);
            }

            Err(_) => panic!("Allocation failed"),
        }
    }

    #[test]
    fn test_object_map_marked_on_alloc() {
        let mem = ImmixConsHeap::<TestHeader>::new();

        match mem.alloc(42usize) {
            Ok(ptr) => {
                let ptr = ptr.cast::<u8>().as_nonnull();
                let block_base = ptr.map_addr(|p| {
                    let masked_p = p.get() & constants::BLOCK_PTR_MASK;
                    unsafe { NonZero::new_unchecked(masked_p) }
                });
                let handle = unsafe { BlockHandle::new_without_providence(block_base) };
                let object_offset = unsafe { ptr.offset_from_unsigned(block_base) };
                let meta = handle.get_meta();
                assert!(meta.is_object_marked(object_offset));
            }

            Err(_) => panic!("Allocation failed"),
        }
    }

    #[test]
    fn test_header() {
        let mem = ImmixConsHeap::<TestHeader>::new();

        match mem.alloc(String::from("foo")) {
            Ok(s) => {
                let untyped_ptr = s.as_untyped();
                let header_ptr = ImmixConsHeap::<TestHeader>::get_header(untyped_ptr);
                let header = unsafe { &*header_ptr.as_ptr() as &TestHeader };

                assert!(header.type_id() == TestTypeId::Stringish);
            }

            Err(_) => panic!("Allocation failed"),
        }
    }

    #[test]
    fn test_gc_stackscan() {
        let mem = ImmixConsHeap::<TestHeader>::new();

        // keep a set of pointers on the stack
        const COUNT: usize = 100;
        let mut obs: [_; COUNT] = [mem.alloc(99).unwrap(); COUNT];
        for ptr in obs.each_mut() {
            *ptr = mem.alloc(99).unwrap();
        }

        // check that they're not marked yet
        for ptr in obs {
            let header: RawPtr<TestHeader> = ImmixConsHeap::get_header(ptr.as_untyped());
            assert!(unsafe { header.as_ref().mark_is(Mark::Allocated) });
        }

        let mut tracer = HeapTracer::new();
        mem.gc(&mut tracer).unwrap();

        // now they should be marked
        for ptr in obs {
            let header: RawPtr<TestHeader> = ImmixConsHeap::get_header(ptr.as_untyped());
            assert!(unsafe { header.as_ref().mark_is(Mark::White) });
        }
    }

    #[test]
    fn test_gc_trace() {
        let mem = ImmixConsHeap::<TestHeader>::new();

        const COUNT: u8 = 100;
        let mut head = mem.alloc(List::tail(0)).unwrap();
        for i in 1..COUNT {
            head = mem.alloc(List::new(i, head)).unwrap();
        }

        let mut tracer = TraceProxy::new();
        mem.gc(&mut tracer).unwrap();

        // such unsafe!
        unsafe {
            let mut count = 99;
            while let Some(next) = head.as_ref().next {
                let header: RawPtr<TestHeader> = ImmixConsHeap::get_header(head.as_untyped());
                assert!(header.as_ref().mark_is(Mark::White));
                assert!(head.as_ref().value == count);
                head = next;
                count -= 1;
            }
            assert!(count == 0);
        }
    }
}
