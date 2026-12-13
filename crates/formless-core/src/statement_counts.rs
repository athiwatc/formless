//! Scoped SQLite statement counters for tests with a private connection.

use rusqlite::{ffi, Connection};
use std::cell::Cell;
use std::ffi::{c_int, c_uint, c_void, CStr};

struct Group<'a> {
    prefixes: &'a [&'a [u8]],
    count: Cell<usize>,
}

unsafe extern "C" fn count<const N: usize>(
    _: c_uint,
    context: *mut c_void,
    _: *mut c_void,
    sql: *mut c_void,
) -> c_int {
    // SAFETY: registration passes a shared reference to this exact array type.
    // SQLite calls synchronously and the guard unregisters before the array drops.
    let groups = unsafe { &*context.cast::<[Group<'_>; N]>() };
    // SAFETY: the SQLITE_TRACE_STMT event supplies a NUL-terminated SQL string
    // or trigger comment that remains valid until this callback returns.
    let sql = unsafe { CStr::from_ptr(sql.cast()) }.to_bytes();
    for group in groups {
        if group.prefixes.iter().any(|prefix| sql.starts_with(prefix)) {
            group.count.set(group.count.get().saturating_add(1));
        }
    }
    0
}

struct Trace<'a>(&'a Connection);

impl Drop for Trace<'_> {
    fn drop(&mut self) {
        // SAFETY: the connection is still borrowed. A zero mask and null callback
        // disable tracing before SQLite can access the context again.
        unsafe { ffi::sqlite3_trace_v2(self.0.handle(), 0, None, std::ptr::null_mut()) };
    }
}

/// Count each statement once per matching prefix group while running the action.
/// Include the empty byte string in a group to count every trace event.
pub(crate) fn measure<T, const N: usize>(
    conn: &Connection,
    prefixes: [&[&[u8]]; N],
    action: impl FnOnce() -> T,
) -> (T, [usize; N]) {
    let groups = prefixes.map(|prefixes| Group {
        prefixes,
        count: Cell::new(0),
    });
    let trace = Trace(conn);
    // SAFETY: groups outlives trace, which removes the callback even if action
    // panics. The test's private connection invokes only this statement callback.
    let rc = unsafe {
        ffi::sqlite3_trace_v2(
            conn.handle(),
            ffi::SQLITE_TRACE_STMT as c_uint,
            Some(count::<N>),
            std::ptr::from_ref(&groups).cast_mut().cast(),
        )
    };
    assert_eq!(rc, ffi::SQLITE_OK);
    let result = action();
    drop(trace);
    (result, groups.map(|group| group.count.into_inner()))
}

#[test]
fn clears_the_trace_context_when_the_action_unwinds() {
    let conn = Connection::open_in_memory().unwrap();
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        measure(&conn, [&[b"SELECT"]], || panic!("abort measurement"));
    }));
    assert!(panic.is_err());
    // SAFETY: this test owns the live connection. Removing a trace using the
    // legacy API returns the previous context pointer without dereferencing it.
    let previous = unsafe { ffi::sqlite3_trace(conn.handle(), None, std::ptr::null_mut()) };
    assert!(previous.is_null());
}
