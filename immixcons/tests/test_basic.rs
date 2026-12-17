mod common;

use common::AllocRaw;
use common::{HeapProxy, TestHeader, TraceProxy, check_object_and_header};

#[test]
fn test_number() {
    let mem = HeapProxy::<TestHeader, _>::new(check_object_and_header);

    match mem.alloc(0x123456789ABCDEF) {
        Ok(s) => {
            let orig = unsafe { s.as_ref() };
            assert!(*orig == 0x123456789ABCDEF);
        }

        Err(_) => panic!("Allocation failed"),
    }
}

#[test]
fn test_number_collected() {
    let mem = HeapProxy::<TestHeader, _>::new(check_object_and_header);

    match mem.alloc(0x123456789ABCDEF) {
        Ok(s) => {
            let orig = unsafe { s.as_ref() };
            assert!(*orig == 0x123456789ABCDEF);
        }

        Err(_) => panic!("Allocation failed"),
    }

    let mut tracer = TraceProxy::new();
    mem.gc(&mut tracer).unwrap();
}
