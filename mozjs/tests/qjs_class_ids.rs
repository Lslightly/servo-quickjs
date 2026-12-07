/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! QuickJS class ids of embedder classes: each `JSClass` keeps its own id when more classes are in
//! use than the per-thread class id cache has entries, and a later runtime on the same thread
//! registers the classes again although the cache still holds their ids.

use std::ffi::CStr;
use std::ptr;
use std::sync::LazyLock;

use mozjs::context::JSContext;
use mozjs::jsapi::{JSClass, OnNewGlobalHookOption};
use mozjs::jsval::UndefinedValue;
use mozjs::quickjs::sys as qjs;
use mozjs::realm::AutoRealm;
use mozjs::rooted;
use mozjs::rust::wrappers2::{JS_NewGlobalObject, JS_NewObject};
use mozjs::rust::{
    evaluate_script, get_object_class, CompileOptionsWrapper, HandleObject, JSEngine,
    JSEngineHandle, RealmOptions, Runtime, SIMPLE_GLOBAL_CLASS,
};

/// The engine can only be initialized once per process; it is shared by the tests.
static ENGINE: LazyLock<JSEngineHandle> = LazyLock::new(|| {
    let engine = JSEngine::init().unwrap();
    let handle = engine.handle();
    std::mem::forget(engine);
    handle
});

const CLASS: JSClass = JSClass {
    name: c"Cached".as_ptr(),
    flags: 0,
    cOps: ptr::null(),
    spec: ptr::null(),
    ext: ptr::null(),
    oOps: ptr::null(),
};

/// Distinct classes, by address. There are more than the cache has entries, so some share one.
static CLASSES: [JSClass; 1024] = [CLASS; 1024];

fn with_global<R>(f: impl FnOnce(&mut JSContext, HandleObject<'_>) -> R) -> R {
    let mut runtime = Runtime::new(ENGINE.clone());
    let context = runtime.cx();
    let options = RealmOptions::default();
    unsafe {
        rooted!(&in(context) let global = JS_NewGlobalObject(
            context,
            &SIMPLE_GLOBAL_CLASS,
            ptr::null_mut(),
            OnNewGlobalHookOption::FireOnNewGlobalHook,
            &*options,
        ));
        let mut realm = AutoRealm::new_from_handle(context, global.handle());
        f(&mut realm, global.handle())
    }
}

/// Creates an object of each class at `indices`, and returns the QuickJS class id of each class.
fn class_ids(cx: &mut JSContext, indices: impl Iterator<Item = usize>) -> Vec<qjs::JSClassID> {
    let mut ids = vec![0; CLASSES.len()];
    for i in indices {
        let obj = unsafe { JS_NewObject(cx, &CLASSES[i]) };
        assert!(!obj.is_null(), "no object of class {i}");
        assert_eq!(
            unsafe { get_object_class(obj) },
            &CLASSES[i] as *const JSClass,
            "unexpected class for object of class {i}",
        );
        ids[i] = unsafe { qjs::JS_GetClassID(qjs::JSValue::mkptr(qjs::JS_TAG_OBJECT, obj.cast())) };
    }
    ids
}

#[test]
fn each_class_keeps_its_id() {
    let (forward, backward) = with_global(|cx, _| {
        let forward = class_ids(cx, 0..CLASSES.len());
        let backward = class_ids(cx, (0..CLASSES.len()).rev());
        (forward, backward)
    });
    let mut distinct = forward.clone();
    distinct.sort_unstable();
    distinct.dedup();
    assert_eq!(distinct.len(), CLASSES.len(), "classes share a class id");
    assert_eq!(forward, backward);

    // Class ids are process-wide, but each runtime registers the classes it uses.
    let again = with_global(|cx, _| class_ids(cx, 0..CLASSES.len()));
    assert_eq!(forward, again);
}

#[test]
fn native_object_classes() {
    with_global(|cx, global| unsafe {
        for (source, expected) in [
            ("({})", c"Object"),
            ("Object", c"Function"),
            ("(function () {})", c"Function"),
        ] {
            rooted!(&in(cx) let mut value = UndefinedValue());
            let options = CompileOptionsWrapper::new(cx, c"qjs_class_ids".to_owned(), 1);
            assert!(
                evaluate_script(cx, global, source, value.handle_mut(), options).is_ok(),
                "{source}"
            );
            assert!(value.get().is_object(), "{source}");
            let class = get_object_class(value.get().to_object())
                .as_ref()
                .expect("get_object_class returned null");
            assert_eq!(CStr::from_ptr(class.name), expected, "{source}");
        }
    });
}
