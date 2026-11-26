//! The OpenFX C ABI (OpenFX 1.5 headers, BSD-3-Clause, `ofxCore.h`, `ofxProperty.h`,
//! `ofxImageEffect.h`, `ofxParam.h`, `ofxMemory.h`, `ofxMultiThread.h`, `ofxMessage.h`,
//! `ofxProgress.h`, `ofxTimeLine.h`, `ofxInteract.h`, `ofxDrawSuite.h`, `ofxGPURender.h`), transcribed by hand. Suite structs keep the
//! headers' member order: plug-ins call through them by offset.

#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals, dead_code)]

use std::ffi::{c_char, c_int, c_uint, c_void};

pub type OfxStatus = c_int;
pub type OfxTime = f64;
pub type OfxPropertySetHandle = *mut c_void;
pub type OfxImageEffectHandle = *mut c_void;
pub type OfxImageClipHandle = *mut c_void;
pub type OfxImageMemoryHandle = *mut c_void;
pub type OfxParamHandle = *mut c_void;
pub type OfxParamSetHandle = *mut c_void;
pub type OfxMutexHandle = *mut c_void;
pub type OfxInteractHandle = *mut c_void;

pub const kOfxStatOK: OfxStatus = 0;
pub const kOfxStatFailed: OfxStatus = 1;
pub const kOfxStatErrFatal: OfxStatus = 2;
pub const kOfxStatErrUnknown: OfxStatus = 3;
pub const kOfxStatErrMissingHostFeature: OfxStatus = 4;
pub const kOfxStatErrUnsupported: OfxStatus = 5;
pub const kOfxStatErrExists: OfxStatus = 6;
pub const kOfxStatErrFormat: OfxStatus = 7;
pub const kOfxStatErrMemory: OfxStatus = 8;
pub const kOfxStatErrBadHandle: OfxStatus = 9;
pub const kOfxStatErrBadIndex: OfxStatus = 10;
pub const kOfxStatErrValue: OfxStatus = 11;
pub const kOfxStatReplyYes: OfxStatus = 12;
pub const kOfxStatReplyNo: OfxStatus = 13;
pub const kOfxStatReplyDefault: OfxStatus = 14;
pub const kOfxStatUnlicensed: OfxStatus = 15;
pub const kOfxStatGPUOutOfMemory: OfxStatus = 1001;
pub const kOfxStatGPURenderFailed: OfxStatus = 1002;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct OfxRectD {
    pub x1: f64,
    pub y1: f64,
    pub x2: f64,
    pub y2: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct OfxRangeD {
    pub min: f64,
    pub max: f64,
}

pub type FetchSuite = unsafe extern "C" fn(host: OfxPropertySetHandle, suite_name: *const c_char, suite_version: c_int) -> *const c_void;

#[repr(C)]
pub struct OfxHost {
    pub host: OfxPropertySetHandle,
    pub fetchSuite: FetchSuite,
}

pub type OfxPluginEntryPoint =
    unsafe extern "C" fn(action: *const c_char, handle: *const c_void, in_args: OfxPropertySetHandle, out_args: OfxPropertySetHandle) -> OfxStatus;

#[repr(C)]
pub struct OfxPlugin {
    pub pluginApi: *const c_char,
    pub apiVersion: c_int,
    pub pluginIdentifier: *const c_char,
    pub pluginVersionMajor: c_uint,
    pub pluginVersionMinor: c_uint,
    pub setHost: Option<unsafe extern "C" fn(host: *mut OfxHost)>,
    pub mainEntry: Option<OfxPluginEntryPoint>,
}

pub type OfxGetNumberOfPlugins = unsafe extern "C" fn() -> c_int;
pub type OfxGetPlugin = unsafe extern "C" fn(nth: c_int) -> *mut OfxPlugin;
pub type OfxSetHost = unsafe extern "C" fn(host: *const OfxHost) -> OfxStatus;

type P = OfxPropertySetHandle;
type S = *const c_char;

#[repr(C)]
pub struct OfxPropertySuiteV1 {
    pub propSetPointer: unsafe extern "C" fn(P, S, c_int, *mut c_void) -> OfxStatus,
    pub propSetString: unsafe extern "C" fn(P, S, c_int, S) -> OfxStatus,
    pub propSetDouble: unsafe extern "C" fn(P, S, c_int, f64) -> OfxStatus,
    pub propSetInt: unsafe extern "C" fn(P, S, c_int, c_int) -> OfxStatus,
    pub propSetPointerN: unsafe extern "C" fn(P, S, c_int, *const *mut c_void) -> OfxStatus,
    pub propSetStringN: unsafe extern "C" fn(P, S, c_int, *const S) -> OfxStatus,
    pub propSetDoubleN: unsafe extern "C" fn(P, S, c_int, *const f64) -> OfxStatus,
    pub propSetIntN: unsafe extern "C" fn(P, S, c_int, *const c_int) -> OfxStatus,
    pub propGetPointer: unsafe extern "C" fn(P, S, c_int, *mut *mut c_void) -> OfxStatus,
    pub propGetString: unsafe extern "C" fn(P, S, c_int, *mut *mut c_char) -> OfxStatus,
    pub propGetDouble: unsafe extern "C" fn(P, S, c_int, *mut f64) -> OfxStatus,
    pub propGetInt: unsafe extern "C" fn(P, S, c_int, *mut c_int) -> OfxStatus,
    pub propGetPointerN: unsafe extern "C" fn(P, S, c_int, *mut *mut c_void) -> OfxStatus,
    pub propGetStringN: unsafe extern "C" fn(P, S, c_int, *mut *mut c_char) -> OfxStatus,
    pub propGetDoubleN: unsafe extern "C" fn(P, S, c_int, *mut f64) -> OfxStatus,
    pub propGetIntN: unsafe extern "C" fn(P, S, c_int, *mut c_int) -> OfxStatus,
    pub propReset: unsafe extern "C" fn(P, S) -> OfxStatus,
    pub propGetDimension: unsafe extern "C" fn(P, S, *mut c_int) -> OfxStatus,
}

#[repr(C)]
pub struct OfxImageEffectSuiteV1 {
    pub getPropertySet: unsafe extern "C" fn(OfxImageEffectHandle, *mut P) -> OfxStatus,
    pub getParamSet: unsafe extern "C" fn(OfxImageEffectHandle, *mut OfxParamSetHandle) -> OfxStatus,
    pub clipDefine: unsafe extern "C" fn(OfxImageEffectHandle, S, *mut P) -> OfxStatus,
    pub clipGetHandle: unsafe extern "C" fn(OfxImageEffectHandle, S, *mut OfxImageClipHandle, *mut P) -> OfxStatus,
    pub clipGetPropertySet: unsafe extern "C" fn(OfxImageClipHandle, *mut P) -> OfxStatus,
    pub clipGetImage: unsafe extern "C" fn(OfxImageClipHandle, OfxTime, *const OfxRectD, *mut P) -> OfxStatus,
    pub clipReleaseImage: unsafe extern "C" fn(P) -> OfxStatus,
    pub clipGetRegionOfDefinition: unsafe extern "C" fn(OfxImageClipHandle, OfxTime, *mut OfxRectD) -> OfxStatus,
    pub abort: unsafe extern "C" fn(OfxImageEffectHandle) -> c_int,
    pub imageMemoryAlloc: unsafe extern "C" fn(OfxImageEffectHandle, usize, *mut OfxImageMemoryHandle) -> OfxStatus,
    pub imageMemoryFree: unsafe extern "C" fn(OfxImageMemoryHandle) -> OfxStatus,
    pub imageMemoryLock: unsafe extern "C" fn(OfxImageMemoryHandle, *mut *mut c_void) -> OfxStatus,
    pub imageMemoryUnlock: unsafe extern "C" fn(OfxImageMemoryHandle) -> OfxStatus,
}

/// `paramGetValue` and friends are C-variadic; their table entries are declared with the
/// fixed arguments only (a variadic function pointer is called with the variadic convention by
/// the plug-in, which is what our `...` definitions receive).
#[repr(C)]
pub struct OfxParameterSuiteV1 {
    pub paramDefine: unsafe extern "C" fn(OfxParamSetHandle, S, S, *mut P) -> OfxStatus,
    pub paramGetHandle: unsafe extern "C" fn(OfxParamSetHandle, S, *mut OfxParamHandle, *mut P) -> OfxStatus,
    pub paramSetGetPropertySet: unsafe extern "C" fn(OfxParamSetHandle, *mut P) -> OfxStatus,
    pub paramGetPropertySet: unsafe extern "C" fn(OfxParamHandle, *mut P) -> OfxStatus,
    pub paramGetValue: unsafe extern "C" fn(OfxParamHandle, ...) -> OfxStatus,
    pub paramGetValueAtTime: unsafe extern "C" fn(OfxParamHandle, OfxTime, ...) -> OfxStatus,
    pub paramGetDerivative: unsafe extern "C" fn(OfxParamHandle, OfxTime, ...) -> OfxStatus,
    pub paramGetIntegral: unsafe extern "C" fn(OfxParamHandle, OfxTime, OfxTime, ...) -> OfxStatus,
    pub paramSetValue: unsafe extern "C" fn(OfxParamHandle, ...) -> OfxStatus,
    pub paramSetValueAtTime: unsafe extern "C" fn(OfxParamHandle, OfxTime, ...) -> OfxStatus,
    pub paramGetNumKeys: unsafe extern "C" fn(OfxParamHandle, *mut c_uint) -> OfxStatus,
    pub paramGetKeyTime: unsafe extern "C" fn(OfxParamHandle, c_uint, *mut OfxTime) -> OfxStatus,
    pub paramGetKeyIndex: unsafe extern "C" fn(OfxParamHandle, OfxTime, c_int, *mut c_int) -> OfxStatus,
    pub paramDeleteKey: unsafe extern "C" fn(OfxParamHandle, OfxTime) -> OfxStatus,
    pub paramDeleteAllKeys: unsafe extern "C" fn(OfxParamHandle) -> OfxStatus,
    pub paramCopy: unsafe extern "C" fn(OfxParamHandle, OfxParamHandle, OfxTime, *const OfxRangeD) -> OfxStatus,
    pub paramEditBegin: unsafe extern "C" fn(OfxParamSetHandle, S) -> OfxStatus,
    pub paramEditEnd: unsafe extern "C" fn(OfxParamSetHandle) -> OfxStatus,
}

#[repr(C)]
pub struct OfxMemorySuiteV1 {
    pub memoryAlloc: unsafe extern "C" fn(*mut c_void, usize, *mut *mut c_void) -> OfxStatus,
    pub memoryFree: unsafe extern "C" fn(*mut c_void) -> OfxStatus,
}

pub type OfxThreadFunctionV1 = unsafe extern "C" fn(thread_index: c_uint, thread_max: c_uint, custom_arg: *mut c_void);

#[repr(C)]
pub struct OfxMultiThreadSuiteV1 {
    pub multiThread: unsafe extern "C" fn(Option<OfxThreadFunctionV1>, c_uint, *mut c_void) -> OfxStatus,
    pub multiThreadNumCPUs: unsafe extern "C" fn(*mut c_uint) -> OfxStatus,
    pub multiThreadIndex: unsafe extern "C" fn(*mut c_uint) -> OfxStatus,
    pub multiThreadIsSpawnedThread: unsafe extern "C" fn() -> c_int,
    pub mutexCreate: unsafe extern "C" fn(*mut OfxMutexHandle, c_int) -> OfxStatus,
    pub mutexDestroy: unsafe extern "C" fn(OfxMutexHandle) -> OfxStatus,
    pub mutexLock: unsafe extern "C" fn(OfxMutexHandle) -> OfxStatus,
    pub mutexUnLock: unsafe extern "C" fn(OfxMutexHandle) -> OfxStatus,
    pub mutexTryLock: unsafe extern "C" fn(OfxMutexHandle) -> OfxStatus,
}

#[repr(C)]
pub struct OfxMessageSuiteV2 {
    pub message: unsafe extern "C" fn(*mut c_void, S, S, S, ...) -> OfxStatus,
    pub setPersistentMessage: unsafe extern "C" fn(*mut c_void, S, S, S, ...) -> OfxStatus,
    pub clearPersistentMessage: unsafe extern "C" fn(*mut c_void) -> OfxStatus,
}

#[repr(C)]
pub struct OfxProgressSuiteV1 {
    pub progressStart: unsafe extern "C" fn(*mut c_void, S) -> OfxStatus,
    pub progressUpdate: unsafe extern "C" fn(*mut c_void, f64) -> OfxStatus,
    pub progressEnd: unsafe extern "C" fn(*mut c_void) -> OfxStatus,
}

#[repr(C)]
pub struct OfxProgressSuiteV2 {
    pub progressStart: unsafe extern "C" fn(*mut c_void, S, S) -> OfxStatus,
    pub progressUpdate: unsafe extern "C" fn(*mut c_void, f64) -> OfxStatus,
    pub progressEnd: unsafe extern "C" fn(*mut c_void) -> OfxStatus,
}

#[repr(C)]
pub struct OfxTimeLineSuiteV1 {
    pub getTime: unsafe extern "C" fn(*mut c_void, *mut f64) -> OfxStatus,
    pub gotoTime: unsafe extern "C" fn(*mut c_void, f64) -> OfxStatus,
    pub getTimeBounds: unsafe extern "C" fn(*mut c_void, *mut f64, *mut f64) -> OfxStatus,
}

#[repr(C)]
pub struct OfxInteractSuiteV1 {
    pub interactSwapBuffers: unsafe extern "C" fn(OfxInteractHandle) -> OfxStatus,
    pub interactRedraw: unsafe extern "C" fn(OfxInteractHandle) -> OfxStatus,
    pub interactGetPropertySet: unsafe extern "C" fn(OfxInteractHandle, *mut P) -> OfxStatus,
}

#[repr(C)]
pub struct OfxDialogSuiteV1 {
    pub RequestDialog: unsafe extern "C" fn(*mut c_void) -> OfxStatus,
    pub NotifyRedrawPending: unsafe extern "C" fn() -> OfxStatus,
}

#[repr(C)]
pub struct OfxParametricParameterSuiteV1 {
    pub parametricParamGetValue: unsafe extern "C" fn(OfxParamHandle, c_int, OfxTime, f64, *mut f64) -> OfxStatus,
    pub parametricParamGetNControlPoints: unsafe extern "C" fn(OfxParamHandle, c_int, f64, *mut c_int) -> OfxStatus,
    pub parametricParamGetNthControlPoint: unsafe extern "C" fn(OfxParamHandle, c_int, f64, c_int, *mut f64, *mut f64) -> OfxStatus,
    pub parametricParamSetNthControlPoint: unsafe extern "C" fn(OfxParamHandle, c_int, f64, c_int, f64, f64, bool) -> OfxStatus,
    pub parametricParamAddControlPoint: unsafe extern "C" fn(OfxParamHandle, c_int, f64, f64, f64, bool) -> OfxStatus,
    pub parametricParamDeleteControlPoint: unsafe extern "C" fn(OfxParamHandle, c_int, c_int) -> OfxStatus,
    pub parametricParamDeleteAllControlPoints: unsafe extern "C" fn(OfxParamHandle, c_int) -> OfxStatus,
}

/// `OfxImageEffectOpenGLRenderSuiteV1` (`ofxGPURender.h`).
#[repr(C)]
pub struct OfxImageEffectOpenGLRenderSuiteV1 {
    pub clipLoadTexture: unsafe extern "C" fn(OfxImageClipHandle, OfxTime, *const c_char, *const OfxRectD, *mut OfxPropertySetHandle) -> OfxStatus,
    pub clipFreeTexture: unsafe extern "C" fn(OfxPropertySetHandle) -> OfxStatus,
    pub flushResources: unsafe extern "C" fn() -> OfxStatus,
}

// ------------------------------------------------------------------ ofxDrawSuite.h (OFX 1.5)

pub type OfxDrawContextHandle = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct OfxPointD {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct OfxRGBAColourF {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

/// Enums travel as C `int`s; values outside the enum are rejected (`kOfxStatErrValue`).
#[repr(C)]
pub struct OfxDrawSuiteV1 {
    pub getColour: unsafe extern "C" fn(OfxDrawContextHandle, c_int, *mut OfxRGBAColourF) -> OfxStatus,
    pub setColour: unsafe extern "C" fn(OfxDrawContextHandle, *const OfxRGBAColourF) -> OfxStatus,
    pub setLineWidth: unsafe extern "C" fn(OfxDrawContextHandle, f32) -> OfxStatus,
    pub setLineStipple: unsafe extern "C" fn(OfxDrawContextHandle, c_int) -> OfxStatus,
    pub draw: unsafe extern "C" fn(OfxDrawContextHandle, c_int, *const OfxPointD, c_int) -> OfxStatus,
    pub drawText: unsafe extern "C" fn(OfxDrawContextHandle, *const c_char, *const OfxPointD, c_int) -> OfxStatus,
}
