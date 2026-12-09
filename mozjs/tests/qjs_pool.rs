/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! The autorelease pool: what a drain frees, and scopes (`AutoreleasePoolScope`).

use std::cell::{Cell, RefCell};
use std::ptr;
use std::sync::LazyLock;

use mozjs::context::{JSContext, RawJSContext};
#[cfg(all(qjs_lazy_binding, not(feature = "is_js_dom_stub_always_false")))]
use mozjs::glue::JS_GetReservedSlot;
use mozjs::glue::{CreateJobQueue, DeleteJobQueue, JobQueueTraps};
use mozjs::jsapi::{
    self, GCContext, Handle, JSClass, JSClassOps, JSObject, MutableHandleObject,
    OnNewGlobalHookOption,
};
#[cfg(all(qjs_lazy_binding, not(feature = "is_js_dom_stub_always_false")))]
use mozjs::jsval::Int32Value;
use mozjs::jsval::UndefinedValue;
#[cfg(qjs_lazy_binding)]
use mozjs::quickjs::JS_IsDomStub;
use mozjs::quickjs::{
    autorelease_pool_len, dom_stub_usage, drain_autorelease_pool, memory_usage, release_object,
    retain_object, retain_object_count, sys as qjs, AutoreleasePoolScope,
};
#[cfg(all(qjs_lazy_binding, not(feature = "is_js_dom_stub_always_false")))]
use mozjs::quickjs::{
    dom_stub_reflector_ref_count, new_dom_object_for_stub, release_dom_stub_count,
    transfer_dom_stub_data, JS_NewDomStub,
};
use mozjs::realm::AutoRealm;
use mozjs::rooted;
use mozjs::rust::wrappers2::{JS_NewGlobalObject, JS_NewObject, JS_NewPlainObject};
use mozjs::rust::{
    evaluate_script, CompileOptionsWrapper, HandleObject, JSEngine, JSEngineHandle, RealmOptions,
    Runtime, SIMPLE_GLOBAL_CLASS,
};

static ENGINE: LazyLock<JSEngineHandle> = LazyLock::new(|| {
    let engine = JSEngine::init().unwrap();
    let handle = engine.handle();
    std::mem::forget(engine);
    handle
});

fn with_global(f: impl FnOnce(&mut JSContext, HandleObject)) {
    let mut runtime = Runtime::new(ENGINE.clone());
    let cx = runtime.cx();
    unsafe {
        rooted!(&in(cx) let global = JS_NewGlobalObject(
            cx,
            &SIMPLE_GLOBAL_CLASS,
            ptr::null_mut(),
            OnNewGlobalHookOption::FireOnNewGlobalHook,
            &*RealmOptions::default(),
        ));
        let mut realm = AutoRealm::new_from_handle(cx, global.handle());
        let (global, cx) = realm.global_and_reborrow();
        drain_autorelease_pool();
        f(cx, global);
    }
}

fn refs(obj: *mut JSObject) -> i32 {
    unsafe { qjs::JS_GetRefCount(qjs::JSValue::mkptr(qjs::JS_TAG_OBJECT, obj as *mut _)) }
}

#[cfg(all(qjs_lazy_binding, not(feature = "is_js_dom_stub_always_false")))]
#[test]
fn batch_dom_stub_references_are_counted_and_released() {
    with_global(|cx, _| unsafe {
        let reflector = Box::leak(Box::new(FakeReflector {
            dom_js_class: Cell::new(&STUB_CLASS),
        }));
        let stub = JS_NewDomStub(
            cx,
            &STUB_CLASS,
            reflector as *mut _ as *mut std::ffi::c_void,
        );
        assert!(!stub.is_null());

        retain_object_count(stub, 4);
        assert_eq!(refs(stub), 5);
        assert_eq!(dom_stub_reflector_ref_count(stub), 4);
        drain_autorelease_pool();
        assert_eq!(refs(stub), 4);

        release_dom_stub_count(stub, 3);
        assert_eq!(refs(stub), 1);
        assert_eq!(dom_stub_reflector_ref_count(stub), 1);
        release_object(stub);
        drain_autorelease_pool();
    });
}

#[cfg(qjs_lazy_binding)]
#[test]
fn identifies_dom_stubs() {
    with_global(|cx, global| unsafe {
        #[cfg(all(qjs_lazy_binding, not(feature = "is_js_dom_stub_always_false")))]
        {
            let reflector = Box::leak(Box::new(FakeReflector {
                dom_js_class: Cell::new(ptr::null()),
            }));
            let stub = JS_NewDomStub(cx, &STUB_CLASS, reflector as *mut _ as *mut _);
            let materialized = JS_NewObject(cx, &STUB_CLASS);
            assert!(!materialized.is_null());
            let stub_value = qjs::JSValue::mkptr(qjs::JS_TAG_OBJECT, stub.cast());
            let object_value = qjs::JSValue::mkptr(qjs::JS_TAG_OBJECT, materialized.cast());
            let class_id = qjs::JS_GetClassID(stub_value);
            assert_ne!(class_id, qjs::JS_INVALID_CLASS_ID);
            assert_eq!(class_id, qjs::JS_GetClassID(object_value));
            assert!(!qjs::JS_GetOpaque(stub_value, class_id).is_null());
            assert!(JS_IsDomStub(stub));
        }

        let plain = JS_NewPlainObject(cx);
        rooted!(&in(cx) let mut result = UndefinedValue());
        let options = CompileOptionsWrapper::new(cx, c"qjs_pool.js".to_owned(), 1);
        evaluate_script(cx, global, "(function () {})", result.handle_mut(), options).unwrap();
        let function = result.get().to_object();

        for obj in [plain, function] {
            assert!(!obj.is_null());
            assert!(!JS_IsDomStub(obj));
        }
    });
}

#[cfg(all(
    debug_assertions,
    qjs_lazy_binding,
    not(feature = "is_js_dom_stub_always_false")
))]
#[test]
#[should_panic(expected = "release_dom_stub_count called on a non-JSDomStub object")]
fn release_dom_stub_count_requires_a_stub() {
    with_global(|cx, _| unsafe {
        let obj = JS_NewPlainObject(cx);
        release_dom_stub_count(obj, 1);
    });
}

fn eval_bool(cx: &mut JSContext, global: HandleObject, source: &str) -> bool {
    rooted!(&in(cx) let mut rval = UndefinedValue());
    let options = CompileOptionsWrapper::new(cx, c"qjs_pool.js".to_owned(), 1);
    evaluate_script(cx, global, source, rval.handle_mut(), options).unwrap();
    rval.get().to_boolean()
}

thread_local! {
    /// Objects `Owner`s hold counted references to; each owner's finalizer releases one.
    static OWNED: RefCell<Vec<*mut JSObject>> = const { RefCell::new(Vec::new()) };
    static OWNED_FREED: Cell<usize> = const { Cell::new(0) };
    /// Reflectors dropped by `finalize_reflector`.
    #[cfg(all(qjs_lazy_binding, not(feature = "is_js_dom_stub_always_false")))]
    static REFLECTOR_FREED: Cell<usize> = const { Cell::new(0) };
}

unsafe extern "C" fn finalize_owner(_: *mut GCContext, _: *mut JSObject) {
    if let Some(owned) = OWNED.with(|o| o.borrow_mut().pop()) {
        release_object(owned);
    }
}

unsafe extern "C" fn finalize_owned(_: *mut GCContext, _: *mut JSObject) {
    OWNED_FREED.with(|f| f.set(f.get() + 1));
}

const fn ops(finalize: unsafe extern "C" fn(*mut GCContext, *mut JSObject)) -> JSClassOps {
    JSClassOps {
        addProperty: None,
        delProperty: None,
        enumerate: None,
        newEnumerate: None,
        resolve: None,
        mayResolve: None,
        finalize: Some(finalize),
        call: None,
        construct: None,
        trace: None,
    }
}

static OWNER_OPS: JSClassOps = ops(finalize_owner);
static OWNED_OPS: JSClassOps = ops(finalize_owned);

static OWNER_CLASS: JSClass = JSClass {
    name: c"Owner".as_ptr(),
    flags: 0,
    cOps: &OWNER_OPS,
    spec: ptr::null(),
    ext: ptr::null(),
    oOps: ptr::null(),
};

static OWNED_CLASS: JSClass = JSClass {
    name: c"Owned".as_ptr(),
    flags: 0,
    cOps: &OWNED_OPS,
    spec: ptr::null(),
    ext: ptr::null(),
    oOps: ptr::null(),
};

#[test]
fn batch_free_at_zero_releases_immediately() {
    with_global(|cx, _| unsafe {
        OWNED_FREED.with(|f| f.set(0));
        let obj = JS_NewObject(cx, &OWNED_CLASS);
        assert!(!obj.is_null());
        retain_object_count(obj, 2);
        drain_autorelease_pool();
        assert_eq!(refs(obj), 2);

        let rt = jsapi::JS_GetRuntime(cx.raw_cx()) as *mut qjs::JSRuntime;
        qjs::JS_FreeValueRTCount(
            rt,
            qjs::JSValue::mkptr(qjs::JS_TAG_OBJECT, obj as *mut _),
            2,
        );
        assert_eq!(OWNED_FREED.with(Cell::get), 1);
    });
}

/// Like Servo's DOM finalizer, read slot zero on either representation.
#[cfg(all(qjs_lazy_binding, not(feature = "is_js_dom_stub_always_false")))]
unsafe extern "C" fn finalize_reflector(_: *mut GCContext, obj: *mut JSObject) {
    let mut value = UndefinedValue();
    JS_GetReservedSlot(obj, 0, &mut value);
    let dom_ptr = if value.is_undefined() {
        ptr::null_mut()
    } else {
        value.to_private()
    };
    if !dom_ptr.is_null() {
        drop(Box::from_raw(dom_ptr as *mut FakeReflector));
        REFLECTOR_FREED.with(|f| f.set(f.get() + 1));
    }
}

#[cfg(all(qjs_lazy_binding, not(feature = "is_js_dom_stub_always_false")))]
static STUB_OPS: JSClassOps = ops(finalize_reflector);

#[cfg(all(qjs_lazy_binding, not(feature = "is_js_dom_stub_always_false")))]
static STUB_CLASS: JSClass = JSClass {
    name: c"Stub".as_ptr(),
    // The DOM node in slot zero and a slot to verify other data survives materialization.
    flags: 2 << jsapi::JSCLASS_RESERVED_SLOTS_SHIFT,
    cOps: &STUB_OPS,
    spec: ptr::null(),
    ext: ptr::null(),
    oOps: ptr::null(),
};

#[repr(C)]
#[cfg(all(qjs_lazy_binding, not(feature = "is_js_dom_stub_always_false")))]
struct FakeReflector {
    dom_js_class: Cell<*const JSClass>,
}

#[test]
fn memory_usage_reports_dom_stubs() {
    with_global(|_cx, _| {
        let (obj_count, obj_size, stub_count, stub_size) = memory_usage();
        assert!(obj_count > 0 && obj_size > 0);
        assert_eq!((stub_count, stub_size), (0, 0));
        assert_eq!(dom_stub_usage(), (0, 0));

        #[cfg(all(qjs_lazy_binding, not(feature = "is_js_dom_stub_always_false")))]
        unsafe {
            let reflector = Box::into_raw(Box::new(FakeReflector {
                dom_js_class: Cell::new(ptr::null()),
            }));
            let stub = JS_NewDomStub(_cx, &STUB_CLASS, reflector.cast());
            assert!(!stub.is_null());

            let (count, size) = dom_stub_usage();
            assert_eq!(count, 1);
            assert!(size > 0);
            let (_, _, stub_count, stub_size) = memory_usage();
            assert_eq!((stub_count, stub_size), (count, size));

            drain_autorelease_pool();
            assert_eq!(dom_stub_usage(), (0, 0));
        }
    });
}

#[cfg(all(qjs_lazy_binding, not(feature = "is_js_dom_stub_always_false")))]
#[test]
fn dom_stub_pool_entries_do_not_change_reflector_counts() {
    with_global(|cx, _| unsafe {
        let reflector = Box::into_raw(Box::new(FakeReflector {
            dom_js_class: Cell::new(&STUB_CLASS),
        }));
        let pool_len = autorelease_pool_len();
        let stub = JS_NewDomStub(cx, &STUB_CLASS, reflector.cast());
        assert!(!stub.is_null());
        assert_eq!(autorelease_pool_len(), pool_len + 1);
        assert_eq!(refs(stub), 1);
        assert_eq!(dom_stub_reflector_ref_count(stub), 0);

        retain_object(stub);
        rooted!(&in(cx) let temporary = stub);
        assert_eq!(refs(temporary.get()), 3);
        assert_eq!(dom_stub_reflector_ref_count(stub), 1);

        drain_autorelease_pool();
        assert_eq!(refs(stub), 1);
        assert_eq!(dom_stub_reflector_ref_count(stub), 1);

        // Releasing the last Rust reference parks it in the pool until the next drain.
        release_object(stub);
        assert_eq!(refs(stub), 1);
        assert_eq!(dom_stub_reflector_ref_count(stub), 0);
        drain_autorelease_pool();
    });
}

/// A drain on either side of the transfer must leave the node owned by the real object.
#[cfg(all(qjs_lazy_binding, not(feature = "is_js_dom_stub_always_false")))]
#[test]
fn materialization_transfers_stub_data_and_reflector_counts() {
    for drain_before_transfer in [false, true] {
        with_global(|cx, global| unsafe {
            REFLECTOR_FREED.with(|f| f.set(0));
            let reflector = Box::into_raw(Box::new(FakeReflector {
                dom_js_class: Cell::new(&STUB_CLASS),
            }));
            let stub = JS_NewDomStub(cx, &STUB_CLASS, reflector.cast());
            jsapi::JS_SetReservedSlot(stub, 1, &Int32Value(42));

            retain_object_count(stub, 3);
            release_object(stub);
            assert_eq!(refs(stub), 3);

            let obj = new_dom_object_for_stub(cx, stub, &STUB_CLASS, global.get());
            assert!(!obj.is_null());
            let stub_value = qjs::JSValue::mkptr(qjs::JS_TAG_OBJECT, stub.cast());
            let obj_value = qjs::JSValue::mkptr(qjs::JS_TAG_OBJECT, obj.cast());
            let class_id = qjs::JS_GetClassID(stub_value);
            let data = qjs::JS_GetOpaque(stub_value, class_id);
            assert!(!data.is_null());
            assert_eq!(qjs::JS_GetClassID(obj_value), class_id);
            assert!(qjs::JS_GetOpaque(obj_value, class_id).is_null());
            assert_eq!(dom_stub_reflector_ref_count(stub), 2);
            // Preserve the new object across an early drain of both adopted references.
            retain_object(obj);
            if drain_before_transfer {
                drain_autorelease_pool();
                assert_eq!(refs(stub), 2);
                assert_eq!(refs(obj), 1);
            }
            transfer_dom_stub_data(stub, obj);
            if drain_before_transfer {
                assert_eq!(dom_stub_usage().0, 0);
            } else {
                assert_eq!(refs(stub), 1);
                assert_eq!(dom_stub_reflector_ref_count(stub), 0);
                assert!(qjs::JS_GetOpaque(stub_value, class_id).is_null());
            }
            assert_eq!(qjs::JS_GetOpaque(obj_value, class_id), data);

            let mut slot = UndefinedValue();
            JS_GetReservedSlot(obj, 0, &mut slot);
            assert_eq!(slot.to_private(), reflector.cast());
            JS_GetReservedSlot(obj, 1, &mut slot);
            assert_eq!(slot.to_int32(), 42);

            release_object(obj);
            drain_autorelease_pool();
            assert_eq!(refs(obj), 2);
            assert_eq!(REFLECTOR_FREED.with(Cell::get), 0);

            release_object(obj);
            release_object(obj);
            drain_autorelease_pool();
            assert_eq!(REFLECTOR_FREED.with(Cell::get), 1);
        });
    }
}

/// The drain frees the owned objects' entries first, then the owners, whose finalizers drop the
/// owned objects' last references, which go to the pool in the middle of the drain. Optimized
/// builds lost those entries when the drain went through `&mut Cx`; CI runs this test in an
/// optimized ASan build too.
#[test]
fn drains_free_what_finalizers_release() {
    with_global(|cx, _| unsafe {
        const N: usize = 1000;
        for _ in 0..N {
            assert!(!JS_NewObject(cx, &OWNER_CLASS).is_null());
        }
        for _ in 0..N {
            let owned = JS_NewObject(cx, &OWNED_CLASS);
            assert!(!owned.is_null());
            retain_object(owned);
            OWNED.with(|o| o.borrow_mut().push(owned));
        }
        drain_autorelease_pool();
        assert_eq!(OWNED_FREED.with(Cell::get), N);
        assert_eq!(autorelease_pool_len(), 0);
    });
}

#[test]
fn scopes_release_only_their_own_entries() {
    with_global(|cx, _| unsafe {
        let outer = JS_NewPlainObject(cx);
        let entries = autorelease_pool_len();
        {
            let _scope = AutoreleasePoolScope::new();
            for _ in 0..100 {
                assert!(!JS_NewPlainObject(cx).is_null());
            }
            assert_eq!(autorelease_pool_len(), entries + 100);
        }
        assert_eq!(autorelease_pool_len(), entries);
        assert_eq!(refs(outer), 1);
    });
}

/// Servo's trap: the incumbent global is the current one.
unsafe extern "C" fn get_host_defined_data(
    cx: *mut RawJSContext,
    incumbent: MutableHandleObject,
    data: MutableHandleObject,
) -> bool {
    incumbent.set(jsapi::CurrentGlobalOrNull(cx));
    data.set(ptr::null_mut());
    true
}

/// Servo's checkpoint loop, reduced to running the JS microtasks, with a scope per microtask.
unsafe extern "C" fn run_jobs(cx: *mut RawJSContext) {
    rooted!(in(cx) let mut task = UndefinedValue());
    while jsapi::HasAnyMicroTasks(cx) {
        let _scope = AutoreleasePoolScope::new();
        mozjs::glue::JS_DequeueNextMicroTask(cx, task.handle_mut().into());
        let task = jsapi::ToMaybeWrappedJSMicroTask(&*task);
        assert!(jsapi::RunJSMicroTask(
            cx,
            Handle::from_marked_location(&task)
        ));
    }
}

static TRAPS: JobQueueTraps = JobQueueTraps {
    getHostDefinedData: Some(get_host_defined_data),
    getHostDefinedGlobal: None,
    runJobs: Some(run_jobs),
    traceNonGCThingMicroTask: None,
};

fn with_job_queue(f: impl FnOnce(&mut JSContext, HandleObject)) {
    with_global(|cx, global| unsafe {
        let queue = CreateJobQueue(&TRAPS);
        jsapi::SetJobQueue(cx.raw_cx(), queue as *mut jsapi::JobQueue);
        f(cx, global);
        jsapi::SetJobQueue(cx.raw_cx(), ptr::null_mut());
        DeleteJobQueue(queue);
    });
}

/// Each `then()` and `await` asks the trap for the incumbent global (patch Q32's hook), whose
/// out-parameters go to the pool; the hook releases them again.
#[test]
fn then_calls_leave_no_pool_entries() {
    with_job_queue(|cx, global| {
        let entries = autorelease_pool_len();
        assert!(eval_bool(
            cx,
            global,
            "let p = Promise.resolve(); for (let i = 0; i < 10000; i++) p.then(() => {}); true"
        ));
        assert!(autorelease_pool_len() - entries < 100);
        unsafe { jsapi::RunJobs(cx.raw_cx()) };
    });
}

#[test]
fn microtask_scopes_free_finished_jobs() {
    with_job_queue(|cx, global| {
        let entries = autorelease_pool_len();
        assert!(eval_bool(
            cx,
            global,
            "var done = false; (async () => { for (let i = 0; i < 10000; i++) await null; done = true; })(); true"
        ));
        unsafe { jsapi::RunJobs(cx.raw_cx()) };
        assert!(eval_bool(cx, global, "done"));
        assert!(
            autorelease_pool_len() - entries < 100,
            "{}",
            autorelease_pool_len() - entries
        );
    });
}
