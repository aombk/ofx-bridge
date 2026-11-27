// A tiny OpenFX plug-in for effectcraft-helper-ofx's tests (tests/it): worker processes and
// frames fetched during a render. Original work under the project licence (MIT OR
// Apache-2.0); it includes the BSD-3-Clause OpenFX headers. Test input only: never bundled,
// never committed as a binary.
//
// Filter context (Source, Output), float RGBA. It renders Source × `gain` (colour channels),
// and:
// - `crash` on: the render crashes the process (writes through a null pointer);
// - `hang` on: the render never ends (sleeps for an hour);
// - `fetch` ≠ 0: the render reads Source at time + `fetch` frames instead of the current time,
//   asked for during the render (it says it reads other times but doesn't announce which with
//   GetFramesNeeded), so the host fetches it on demand;
// - `report` on: every output pixel is what the host told it, as numbers: (the render's
//   status flags: interactive + 2 × draft + 4 × sequential, changes of `gain` heard as user
//   edits, changes of `gain` heard as time changes, presses of the `bump` button: 1 each when
//   the press could read Source, 0.5 when not) since the process started.
//
// Build: tools/build-test-plugin.ps1 (MSVC x64; the OpenFX SDK's include folder).

#include <chrono>
#include <cstring>
#include <thread>
#include "ofxImageEffect.h"

#ifdef _WIN32
#define EXPORT __declspec(dllexport)
#else
#define EXPORT __attribute__((visibility("default")))
#endif

static OfxHost *gHost = nullptr;
static OfxPropertySuiteV1 *gProp = nullptr;
static OfxImageEffectSuiteV1 *gEffect = nullptr;
static OfxParameterSuiteV1 *gParam = nullptr;
static int gEdited = 0, gTimed = 0;
static double gPressed = 0;

static OfxParamHandle param(OfxImageEffectHandle effect, const char *name) {
    OfxParamSetHandle set = nullptr;
    gEffect->getParamSet(effect, &set);
    OfxParamHandle p = nullptr;
    gParam->paramGetHandle(set, name, &p, nullptr);
    return p;
}

static OfxStatus describe(OfxImageEffectHandle effect) {
    gProp = (OfxPropertySuiteV1 *)gHost->fetchSuite(gHost->host, kOfxPropertySuite, 1);
    gEffect = (OfxImageEffectSuiteV1 *)gHost->fetchSuite(gHost->host, kOfxImageEffectSuite, 1);
    gParam = (OfxParameterSuiteV1 *)gHost->fetchSuite(gHost->host, kOfxParameterSuite, 1);
    if (!gProp || !gEffect || !gParam) return kOfxStatErrMissingHostFeature;
    OfxPropertySetHandle props = nullptr;
    gEffect->getPropertySet(effect, &props);
    gProp->propSetString(props, kOfxPropLabel, 0, "Worker Test");
    gProp->propSetString(props, kOfxImageEffectPluginPropGrouping, 0, "ofx-bridge Test");
    gProp->propSetString(props, kOfxImageEffectPropSupportedContexts, 0, kOfxImageEffectContextFilter);
    gProp->propSetString(props, kOfxImageEffectPropSupportedPixelDepths, 0, kOfxBitDepthFloat);
    gProp->propSetInt(props, kOfxImageEffectPropTemporalClipAccess, 0, 1);
    return kOfxStatOK;
}

static OfxStatus describeInContext(OfxImageEffectHandle effect) {
    OfxPropertySetHandle props = nullptr;
    gEffect->clipDefine(effect, kOfxImageEffectSimpleSourceClipName, &props);
    gProp->propSetString(props, kOfxImageEffectPropSupportedComponents, 0, kOfxImageComponentRGBA);
    gProp->propSetInt(props, kOfxImageEffectPropTemporalClipAccess, 0, 1);
    gEffect->clipDefine(effect, kOfxImageEffectOutputClipName, &props);
    gProp->propSetString(props, kOfxImageEffectPropSupportedComponents, 0, kOfxImageComponentRGBA);
    OfxParamSetHandle set = nullptr;
    gEffect->getParamSet(effect, &set);
    gParam->paramDefine(set, kOfxParamTypeDouble, "gain", &props);
    gProp->propSetString(props, kOfxPropLabel, 0, "Gain");
    gProp->propSetDouble(props, kOfxParamPropDefault, 0, 1.0);
    gParam->paramDefine(set, kOfxParamTypeBoolean, "crash", &props);
    gProp->propSetString(props, kOfxPropLabel, 0, "Crash");
    gParam->paramDefine(set, kOfxParamTypeBoolean, "hang", &props);
    gProp->propSetString(props, kOfxPropLabel, 0, "Hang");
    gParam->paramDefine(set, kOfxParamTypeInteger, "fetch", &props);
    gProp->propSetString(props, kOfxPropLabel, 0, "Fetch Frame Offset");
    gProp->propSetInt(props, kOfxParamPropMin, 0, -100);
    gProp->propSetInt(props, kOfxParamPropMax, 0, 100);
    gParam->paramDefine(set, kOfxParamTypeBoolean, "report", &props);
    gProp->propSetString(props, kOfxPropLabel, 0, "Report");
    gParam->paramDefine(set, kOfxParamTypePushButton, "bump", &props);
    gProp->propSetString(props, kOfxPropLabel, 0, "Bump");
    return kOfxStatOK;
}

static OfxStatus instanceChanged(OfxImageEffectHandle effect, OfxPropertySetHandle inArgs) {
    char *type = nullptr, *name = nullptr, *reason = nullptr;
    gProp->propGetString(inArgs, kOfxPropType, 0, &type);
    gProp->propGetString(inArgs, kOfxPropName, 0, &name);
    gProp->propGetString(inArgs, kOfxPropChangeReason, 0, &reason);
    if (!type || !name || !reason || strcmp(type, kOfxTypeParameter) != 0) return kOfxStatReplyDefault;
    if (strcmp(name, "gain") == 0) {
        if (strcmp(reason, kOfxChangeUserEdited) == 0) gEdited++;
        if (strcmp(reason, kOfxChangeTime) == 0) gTimed++;
    }
    if (strcmp(name, "bump") == 0) {
        // a press counts 1 when the plug-in could read its input then, 0.5 when it couldn't
        OfxTime time = 0;
        gProp->propGetDouble(inArgs, kOfxPropTime, 0, &time);
        OfxImageClipHandle src = nullptr;
        OfxPropertySetHandle img = nullptr;
        gEffect->clipGetHandle(effect, kOfxImageEffectSimpleSourceClipName, &src, nullptr);
        bool read = src && gEffect->clipGetImage(src, time, nullptr, &img) == kOfxStatOK && img;
        if (read) gEffect->clipReleaseImage(img);
        gPressed += read ? 1.0 : 0.5;
    }
    return kOfxStatOK;
}

static OfxStatus render(OfxImageEffectHandle effect, OfxPropertySetHandle inArgs) {
    OfxTime time = 0;
    gProp->propGetDouble(inArgs, kOfxPropTime, 0, &time);
    double gain = 1;
    gParam->paramGetValueAtTime(param(effect, "gain"), time, &gain);
    int crash = 0, hang = 0, fetch = 0;
    gParam->paramGetValueAtTime(param(effect, "crash"), time, &crash);
    gParam->paramGetValueAtTime(param(effect, "hang"), time, &hang);
    gParam->paramGetValueAtTime(param(effect, "fetch"), time, &fetch);
    int report = 0;
    gParam->paramGetValueAtTime(param(effect, "report"), time, &report);
    int interactive = 0, draft = 0, sequential = 0;
    gProp->propGetInt(inArgs, kOfxImageEffectPropInteractiveRenderStatus, 0, &interactive);
    gProp->propGetInt(inArgs, kOfxImageEffectPropRenderQualityDraft, 0, &draft);
    gProp->propGetInt(inArgs, kOfxImageEffectPropSequentialRenderStatus, 0, &sequential);
    const float said[4] = {(float)(interactive + 2 * draft + 4 * sequential), (float)gEdited, (float)gTimed, (float)gPressed};
    if (crash) {
        volatile int *nowhere = nullptr;
        *nowhere = 1;
    }
    if (hang) std::this_thread::sleep_for(std::chrono::hours(1));
    OfxImageClipHandle src = nullptr, dst = nullptr;
    gEffect->clipGetHandle(effect, kOfxImageEffectSimpleSourceClipName, &src, nullptr);
    gEffect->clipGetHandle(effect, kOfxImageEffectOutputClipName, &dst, nullptr);
    OfxPropertySetHandle si = nullptr, di = nullptr;
    if (gEffect->clipGetImage(src, time + fetch, nullptr, &si) != kOfxStatOK) return kOfxStatFailed;
    if (gEffect->clipGetImage(dst, time, nullptr, &di) != kOfxStatOK) {
        gEffect->clipReleaseImage(si);
        return kOfxStatFailed;
    }
    void *sp = nullptr, *dp = nullptr;
    int sr = 0, dr = 0, sb[4] = {0}, db[4] = {0};
    gProp->propGetPointer(si, kOfxImagePropData, 0, &sp);
    gProp->propGetPointer(di, kOfxImagePropData, 0, &dp);
    gProp->propGetInt(si, kOfxImagePropRowBytes, 0, &sr);
    gProp->propGetInt(di, kOfxImagePropRowBytes, 0, &dr);
    gProp->propGetIntN(si, kOfxImagePropBounds, 4, sb);
    gProp->propGetIntN(di, kOfxImagePropBounds, 4, db);
    for (int y = db[1]; y < db[3]; y++) {
        float *d = (float *)((char *)dp + (size_t)(y - db[1]) * dr);
        for (int x = db[0]; x < db[2]; x++) {
            float *out = d + (x - db[0]) * 4;
            if (x < sb[0] || x >= sb[2] || y < sb[1] || y >= sb[3]) {
                out[0] = out[1] = out[2] = out[3] = 0;
                continue;
            }
            const float *in = (const float *)((const char *)sp + (size_t)(y - sb[1]) * sr) + (x - sb[0]) * 4;
            for (int c = 0; c < 3; c++) out[c] = (float)(in[c] * gain);
            out[3] = in[3];
            if (report)
                for (int c = 0; c < 4; c++) out[c] = said[c];
        }
    }
    gEffect->clipReleaseImage(si);
    gEffect->clipReleaseImage(di);
    return kOfxStatOK;
}

static OfxStatus pluginMain(const char *action, const void *handle, OfxPropertySetHandle inArgs, OfxPropertySetHandle outArgs) {
    (void)outArgs;
    OfxImageEffectHandle effect = (OfxImageEffectHandle)handle;
    if (strcmp(action, kOfxActionDescribe) == 0) return describe(effect);
    if (strcmp(action, kOfxImageEffectActionDescribeInContext) == 0) return describeInContext(effect);
    if (strcmp(action, kOfxImageEffectActionRender) == 0) return render(effect, inArgs);
    if (strcmp(action, kOfxActionInstanceChanged) == 0) return instanceChanged(effect, inArgs);
    return kOfxStatReplyDefault;
}

static void setHost(OfxHost *h) { gHost = h; }

static OfxPlugin plugin = {kOfxImageEffectPluginApi, 1, "org.ofxbridge.test.WorkerTest", 1, 0, setHost, pluginMain};

extern "C" EXPORT OfxPlugin *OfxGetPlugin(int nth) { return nth == 0 ? &plugin : nullptr; }
extern "C" EXPORT int OfxGetNumberOfPlugins(void) { return 1; }
