/* A small OpenFX filter that shows what a host does. Written from the OpenFX headers only.
 * Parameter "mode": 0 straight (unpremultiplied) output declared in GetClipPreferences
 *  1 IsIdentity: Source two frames earlier   2 the same by clipGetImage in render
 *  3 reads frames time-window..time+window: red = largest error, green = frames refused, blue = frames read
 *  4 red, green = the clip's frame range, blue = effect duration (each / 1000)
 *  5 writes through a null pointer
 *  6 asks for one frame at -window (outside the clip): red = what it got, green = 1 if refused */
#include <math.h>
#include <string.h>
#include "ofxImageEffect.h"
static OfxHost *H; static const OfxPropertySuiteV1 *P; static const OfxImageEffectSuiteV1 *E; static const OfxParameterSuiteV1 *A;
#ifdef BYTE
typedef unsigned char T; /* frame n is filled with n / 255 */
#define DEPTH kOfxBitDepthByte
#define SCALE 255.0
#else
typedef float T;
#define DEPTH kOfxBitDepthFloat
#define SCALE 1.0
#endif
static int param(OfxImageEffectHandle e, const char *n) {
  OfxParamSetHandle s; OfxParamHandle p; int v = 0;
  E->getParamSet(e, &s); A->paramGetHandle(s, n, &p, 0); A->paramGetValue(p, &v); return v;
}
static OfxImageClipHandle clip(OfxImageEffectHandle e, const char *n, OfxPropertySetHandle *p) {
  OfxImageClipHandle c = 0; E->clipGetHandle(e, n, &c, p); return c;
}
static double first(OfxImageClipHandle c, double t) { /* red of the first pixel, or -1 */
  OfxPropertySetHandle i; void *d; double v;
  if (E->clipGetImage(c, t, 0, &i) != kOfxStatOK) return -1;
  P->propGetPointer(i, kOfxImagePropData, 0, &d); v = ((T *)d)[0] / SCALE; E->clipReleaseImage(i); return v;
}
static OfxStatus render(OfxImageEffectHandle e, OfxPropertySetHandle in) {
  OfxTime t; OfxRectI w, b; OfxPropertySetHandle out, cp; void *data; int row;
  int mode = param(e, "mode"), win = param(e, "window");
  double px[4] = {0.8, 0.4, 0.2, 0.5};
  P->propGetDouble(in, kOfxPropTime, 0, &t); P->propGetIntN(in, kOfxImageEffectPropRenderWindow, 4, &w.x1);
  OfxImageClipHandle src = clip(e, "Source", &cp);
  if (mode == 5) *(volatile int *)0 = 1;
  if (mode) px[3] = 1;
  if (mode == 1 || mode == 2) px[0] = px[1] = px[2] = first(src, t - 2);
  if (mode == 3) { px[0] = px[1] = px[2] = 0;
    for (int i = -win; i <= win; i++) { double v = first(src, t + i), err = fabs(v - (t + i) / 255);
      if (v < 0) px[1] += 1 / 255.0; else { px[2] += 1 / 255.0; if (err > px[0]) px[0] = err; } } }
  if (mode == 4) { double r[2], dur; OfxPropertySetHandle ep; P->propGetDoubleN(cp, kOfxImageEffectPropFrameRange, 2, r);
    E->getPropertySet(e, &ep); P->propGetDouble(ep, kOfxImageEffectInstancePropEffectDuration, 0, &dur);
    px[0] = r[0] / 1000; px[1] = r[1] / 1000; px[2] = dur / 1000; }
  if (mode == 6) { double v = first(src, -win); px[0] = v; px[1] = v < 0; px[2] = 0; }
  if (E->clipGetImage(clip(e, "Output", 0), t, 0, &out) != kOfxStatOK) return kOfxStatFailed;
  P->propGetPointer(out, kOfxImagePropData, 0, &data); P->propGetInt(out, kOfxImagePropRowBytes, 0, &row); P->propGetIntN(out, kOfxImagePropBounds, 4, &b.x1);
  for (int y = w.y1; y < w.y2; y++) for (int x = w.x1; x < w.x2; x++) for (int c = 0; c < 4; c++)
    ((T *)((char *)data + (long)(y - b.y1) * row))[4 * (x - b.x1) + c] = (T)(px[c] * SCALE + (SCALE > 1 ? 0.5 : 0));
  E->clipReleaseImage(out); return kOfxStatOK;
}
static OfxStatus entry(const char *a, const void *h, OfxPropertySetHandle in, OfxPropertySetHandle out) {
  OfxImageEffectHandle e = (OfxImageEffectHandle)h; OfxPropertySetHandle p; OfxParamSetHandle s; double t;
  if (!strcmp(a, kOfxActionLoad)) {
#ifdef CRASH_LOAD
    *(volatile int *)0 = 1;
#endif
    P = H->fetchSuite(H->host, kOfxPropertySuite, 1); E = H->fetchSuite(H->host, kOfxImageEffectSuite, 1); A = H->fetchSuite(H->host, kOfxParameterSuite, 1);
    return kOfxStatOK; }
  if (!strcmp(a, kOfxActionDescribe)) { E->getPropertySet(e, &p); P->propSetString(p, kOfxPropLabel, 0, "Host check");
    P->propSetString(p, kOfxImageEffectPropSupportedContexts, 0, kOfxImageEffectContextFilter);
    P->propSetString(p, kOfxImageEffectPropSupportedPixelDepths, 0, DEPTH); P->propSetInt(p, kOfxImageEffectPropTemporalClipAccess, 0, 1);
    P->propSetString(p, kOfxImageEffectPropClipPreferencesSlaveParam, 0, "mode"); return kOfxStatOK; }
  if (!strcmp(a, kOfxImageEffectActionDescribeInContext)) {
    const char *c[] = {"Output", "Source"};
    for (int i = 0; i < 2; i++) { E->clipDefine(e, c[i], &p); P->propSetString(p, kOfxImageEffectPropSupportedComponents, 0, kOfxImageComponentRGBA);
      P->propSetInt(p, kOfxImageEffectPropTemporalClipAccess, 0, i); }
    E->getParamSet(e, &s); const char *n[] = {"mode", "window", "announce"};
    for (int i = 0; i < 3; i++) { A->paramDefine(s, kOfxParamTypeInteger, n[i], &p); P->propSetInt(p, kOfxParamPropDefault, 0, i == 0 ? 2 : 0);
      P->propSetInt(p, kOfxParamPropMin, 0, 0); P->propSetInt(p, kOfxParamPropMax, 0, 100); P->propSetInt(p, kOfxParamPropDisplayMin, 0, 0); P->propSetInt(p, kOfxParamPropDisplayMax, 0, 100); }
    return kOfxStatOK; }
  if (!strcmp(a, kOfxImageEffectActionGetClipPreferences) && param(e, "mode") == 0) { P->propSetString(out, kOfxImageEffectPropPreMultiplication, 0, kOfxImageUnPreMultiplied); return kOfxStatOK; }
  if (!strcmp(a, kOfxImageEffectActionIsIdentity) && param(e, "mode") == 1) { P->propGetDouble(in, kOfxPropTime, 0, &t);
    P->propSetString(out, kOfxPropName, 0, "Source"); P->propSetDouble(out, kOfxPropTime, 0, t - 2); return kOfxStatOK; }
  if (!strcmp(a, kOfxImageEffectActionGetFramesNeeded) && param(e, "announce")) { P->propGetDouble(in, kOfxPropTime, 0, &t); int w = param(e, "window");
    double r[2] = {t - w, t + w}; P->propSetDoubleN(out, "OfxImageClipPropFrameRange_Source", 2, r); return kOfxStatOK; }
  if (!strcmp(a, kOfxImageEffectActionRender)) return render(e, in);
  return kOfxStatReplyDefault;
}
static void setHost(OfxHost *h) { H = h; }
#define STR2(x) #x
#define STR(x) STR2(x)
static OfxPlugin plug = {kOfxImageEffectPluginApi, 1, "test.hostcheck." STR(NAME), 1, 0, setHost, entry};
OfxExport int OfxGetNumberOfPlugins(void) { return 1; }
OfxExport OfxPlugin *OfxGetPlugin(int n) { return n ? 0 : &plug; }
