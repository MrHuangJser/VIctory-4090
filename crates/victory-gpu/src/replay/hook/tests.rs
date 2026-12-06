use super::*;

#[repr(C)]
struct Vtbl {
    methods: [usize; 8],
}

#[repr(C)]
struct Object {
    vtbl: *const Vtbl,
    value: u64,
}

unsafe extern "system" fn add(
    this: *mut c_void,
    a: u64,
    b: u64,
    c: u64,
    d: u64,
    e: f64,
) -> u64 {
    // SAFETY: one of the test's objects.
    unsafe { (*this.cast::<Object>()).value + a + b + c + d + e as u64 }
}

type Add = unsafe extern "system" fn(*mut c_void, u64, u64, u64, u64, f64) -> u64;

unsafe extern "system" fn double(
    this: *mut c_void,
    a: u64,
    b: u64,
    c: u64,
    d: u64,
    e: f64,
) -> u64 {
    // SAFETY: an object with a shim whose first method is `add`.
    unsafe {
        let first = orig::<[Add; 1]>(this)[0];
        first(this, a, b, c, d, e) * 2 + *state::<u64>(this)
    }
}

unsafe fn call(object: &mut Object, slot: usize) -> u64 {
    // SAFETY: an entry of `Add`'s type.
    unsafe {
        let f: Add = std::mem::transmute((*object.vtbl).methods[slot]);
        f((&raw mut *object).cast(), 1, 2, 3, 4, 5.0)
    }
}

#[test]
fn one_object_is_changed_and_changed_back() {
    static STATE: u64 = 1000;
    let vtbl = Vtbl {
        methods: [add as *const () as usize; 8],
    };
    let mut a = Object {
        vtbl: &vtbl,
        value: 100,
    };
    let mut b = Object {
        vtbl: &vtbl,
        value: 200,
    };
    // SAFETY: the test's objects; entries of `Add`'s type.
    unsafe {
        let this: *mut c_void = (&raw mut a).cast();
        let patch = |t: &mut [usize; SLOTS]| {
            t[0] = double as *const () as usize;
            t[2] = noted_entry::<{ QUEUE * SLOTS + 2 }>();
        };
        assert!(install(this, (&raw const STATE).cast(), patch));
        assert!(
            !install(this, (&raw const STATE).cast(), patch),
            "only once"
        );
        assert_eq!(call(&mut a, 0), 230 + 1000);
        assert_eq!(call(&mut a, 1), 115);
        assert_eq!(call(&mut b, 0), 215, "other objects are untouched");
        // Counted, and passed on with all its arguments.
        let before = count(QUEUE, 2);
        assert_eq!(call(&mut a, 2), 115);
        assert_eq!(call(&mut a, 2), 115);
        assert_eq!(count(QUEUE, 2), before + 2);
        // A method that set the table pointer anew.
        let shim = table(this);
        assert!(ours(this));
        a.vtbl = &vtbl;
        assert!(!ours(this));
        again(this, shim, patch);
        assert_eq!(table(this), shim);
        // Or to another table.
        let other = Vtbl {
            methods: [add as *const () as usize; 8],
        };
        a.vtbl = &other;
        again(this, shim, patch);
        assert!(ours(this) && table(this) != shim);
        assert_eq!(call(&mut a, 0), 230 + 1000);
        remove(this);
        assert!(std::ptr::eq(a.vtbl, &other));
        assert_eq!(call(&mut a, 0), 115);
    }
}
