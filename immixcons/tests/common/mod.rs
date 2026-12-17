#![allow(dead_code)]
#![allow(unused_imports)]
#![allow(unused)]

pub use immixcons::{
    AllocError, AllocHeader, AllocObject, AllocRaw, AllocTypeId, ArraySize, HeapError, HeapTracer,
    ImmixConsHeap, Mark, RawPtr, SizeClass, SystemStackInfo, TraceVisitor,
};

use std::cell::Cell;
use std::num::NonZero;
use std::slice::from_raw_parts;

// Magic numbers to validate header and object locations
const MAGIC_HEADER: u64 = 0x0FF1CEC0FFEE;
const MAGIC_OBJECT: u64 = 0xDEADBEEFD00D;

/// Object header type
#[repr(C)]
pub struct TestHeader {
    magic: u64,
    size_class: SizeClass,
    mark: Cell<Mark>,
    type_id: TestTypeId,
    size_bytes: u32,
}

/// Object type ids
#[derive(PartialEq, Copy, Clone)]
pub enum TestTypeId {
    Array,
    Small,
    Medium,
    Big,
    List,
    Usizeish,
}

impl AllocTypeId for TestTypeId {}

impl AllocHeader for TestHeader {
    type TypeId = TestTypeId;

    fn new<O: AllocObject<Self::TypeId>>(size: u32, size_class: SizeClass, mark: Mark) -> Self {
        TestHeader {
            magic: MAGIC_HEADER,
            size_class: size_class,
            mark: Cell::new(mark),
            type_id: O::TYPE_ID,
            size_bytes: size,
        }
    }

    fn new_array(size: u32, size_class: SizeClass, mark: Mark) -> Self {
        TestHeader {
            magic: MAGIC_HEADER,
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

/// Small object type
pub struct Small {
    magic: u64,
    value: u64,
}

/// Medium object type
pub struct Medium {
    magic: u64,
    value: [u8; 384],
}

/// Big object type
/// This should require a 1MB allocation, too big for a block
pub struct Big {
    magic: u64,
    _huge: [u8; 2 ^ 20],
}

impl Big {
    pub fn new() -> Big {
        Big {
            magic: MAGIC_OBJECT,
            _huge: [0u8; 2 ^ 20],
        }
    }
}

/// A simple singly-linked list type
pub struct List {
    magic: u64,
    next: Option<RawPtr<List>>,
    value: usize,
}

impl List {
    pub fn new(value: usize, next: RawPtr<List>) -> List {
        List {
            magic: MAGIC_OBJECT,
            next: Some(next),
            value,
        }
    }

    pub fn tail(value: usize) -> List {
        List {
            magic: MAGIC_OBJECT,
            next: None,
            value,
        }
    }

    pub fn trace<V: TraceVisitor>(&self, v: &mut V) {
        if let Some(next) = self.next {
            v.visit(next.as_untyped());
        }
    }
}

impl AllocObject<TestTypeId> for List {
    const TYPE_ID: TestTypeId = TestTypeId::List;
}

impl AllocObject<TestTypeId> for Big {
    const TYPE_ID: TestTypeId = TestTypeId::Big;
}

impl AllocObject<TestTypeId> for usize {
    const TYPE_ID: TestTypeId = TestTypeId::Usizeish;
}

/// Wrap the tracer in our own struct that will handle proper type identification
pub struct TraceProxy {
    tracer: HeapTracer,
}

impl TraceProxy {
    pub fn new() -> TraceProxy {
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
            TestTypeId::Array => (),
            TestTypeId::Small => (),
            TestTypeId::Medium => (),
            TestTypeId::Big => (),
            TestTypeId::List => {
                let list = object.cast::<List>();
                if let Some(next) = unsafe { list.as_ref().next } {
                    self.tracer.visit(next.as_untyped());
                }
            }
            TestTypeId::Usizeish => (),
        }
        self.tracer.visit(object);
    }

    fn pop(&mut self) -> Option<RawPtr<()>> {
        self.tracer.pop()
    }
}

/// Wrap the AllocRaw API so that we can collect metrics and validate the written data
pub struct HeapProxy<H: AllocHeader, F>
where
    F: Fn(RawPtr<H>, RawPtr<()>) -> Result<(), HeapError>,
{
    heap: ImmixConsHeap<H>,
    visitor: F,
}

impl<H: AllocHeader, F> HeapProxy<H, F>
where
    F: Fn(RawPtr<H>, RawPtr<()>) -> Result<(), HeapError>,
{
    pub fn new(visitor: F) -> HeapProxy<H, F> {
        HeapProxy {
            heap: ImmixConsHeap::new(),
            visitor,
        }
    }
}

pub fn check_object_and_header(
    header: RawPtr<TestHeader>,
    object: RawPtr<()>,
) -> Result<(), HeapError> {
    unsafe {
        let h = header.as_ref();
        assert!(h.magic == MAGIC_HEADER);

        match h.type_id {
            TestTypeId::Array => unimplemented!(),
            TestTypeId::Small => {
                let o = object.cast::<Small>();
                assert!(o.as_ref().magic == MAGIC_OBJECT);
            }
            TestTypeId::Medium => {
                let o = object.cast::<Medium>();
                assert!(o.as_ref().magic == MAGIC_OBJECT);
            }
            TestTypeId::Big => {
                let o = object.cast::<Big>();
                assert!(o.as_ref().magic == MAGIC_OBJECT);
            }
            TestTypeId::List => {
                let o = object.cast::<List>();
                assert!(o.as_ref().magic == MAGIC_OBJECT);
            }
            TestTypeId::Usizeish => (),
        }
    }
    Ok(())
}

impl<H: AllocHeader, F> AllocRaw for HeapProxy<H, F>
where
    F: Fn(RawPtr<H>, RawPtr<()>) -> Result<(), HeapError>,
{
    type Header = H;

    fn alloc<T>(&self, object: T) -> Result<RawPtr<T>, AllocError>
    where
        T: AllocObject<<Self::Header as AllocHeader>::TypeId>,
    {
        self.heap.verify_heap(&self.visitor, false).unwrap();
        let result = self.heap.alloc(object);
        self.heap.verify_heap(&self.visitor, false).unwrap();
        return result;
    }

    fn alloc_array(&self, size_bytes: ArraySize) -> Result<RawPtr<u8>, AllocError> {
        self.heap.alloc_array(size_bytes)
    }

    fn get_header(object: RawPtr<()>) -> RawPtr<Self::Header> {
        ImmixConsHeap::get_header(object)
    }

    fn get_object(header: RawPtr<Self::Header>) -> RawPtr<()> {
        ImmixConsHeap::get_object(header)
    }

    fn gc<V: TraceVisitor>(&self, v: &mut V) -> Result<(), AllocError> {
        self.heap.verify_heap(&self.visitor, false).unwrap();
        let result = self.heap.gc(v);
        self.heap.verify_heap(&self.visitor, true).unwrap();
        return result;
    }
}
