/* own test plug-in, from the OpenFX headers: keeps state that a button sets */
#include <string.h>
#include <stdlib.h>
#include "ofxImageEffect.h"
static OfxHost *H; static const OfxPropertySuiteV1 *P; static const OfxImageEffectSuiteV1 *E; static const OfxParameterSuiteV1 *A;
static int created;
typedef struct { int baked, renders; } S;
static S *st(OfxImageEffectHandle e){ OfxPropertySetHandle p; void *v=0; E->getPropertySet(e,&p); P->propGetPointer(p,kOfxPropInstanceData,0,&v); return v; }
static double dbl(OfxImageEffectHandle e,const char*n){ OfxParamSetHandle s; OfxParamHandle p; double v=0; E->getParamSet(e,&s); A->paramGetHandle(s,n,&p,0); A->paramGetValue(p,&v); return v; }
static int ival(OfxImageEffectHandle e,const char*n){ OfxParamSetHandle s; OfxParamHandle p; int v=0; E->getParamSet(e,&s); A->paramGetHandle(s,n,&p,0); A->paramGetValue(p,&v); return v; }
static OfxStatus entry(const char *a,const void *h,OfxPropertySetHandle in,OfxPropertySetHandle out){
  OfxImageEffectHandle e=(OfxImageEffectHandle)h; OfxPropertySetHandle p; OfxParamSetHandle s;
  if(!strcmp(a,kOfxActionLoad)){ P=H->fetchSuite(H->host,kOfxPropertySuite,1);E=H->fetchSuite(H->host,kOfxImageEffectSuite,1);A=H->fetchSuite(H->host,kOfxParameterSuite,1);return kOfxStatOK;}
  if(!strcmp(a,kOfxActionDescribe)){E->getPropertySet(e,&p);P->propSetString(p,kOfxPropLabel,0,"State");P->propSetString(p,kOfxImageEffectPropSupportedContexts,0,kOfxImageEffectContextFilter);P->propSetString(p,kOfxImageEffectPropSupportedPixelDepths,0,kOfxBitDepthFloat);P->propSetString(p,kOfxImageEffectPropClipPreferencesSlaveParam,0,"straight");return kOfxStatOK;}
  if(!strcmp(a,kOfxImageEffectActionDescribeInContext)){const char*c[]={"Output","Source"};for(int i=0;i<2;i++){E->clipDefine(e,c[i],&p);P->propSetString(p,kOfxImageEffectPropSupportedComponents,0,kOfxImageComponentRGBA);}
    E->getParamSet(e,&s);A->paramDefine(s,kOfxParamTypePushButton,"bake",&p);
    {int v=0;P->propGetInt(H->host,"OfxParamHostPropSupportsStrChoice",0,&v);A->paramDefine(s,v?"OfxParamTypeStrChoice":kOfxParamTypeChoice,"look",&p);P->propSetString(p,kOfxParamPropChoiceOption,0,"One");P->propSetString(p,kOfxParamPropChoiceOption,1,"Two");}
 A->paramDefine(s,kOfxParamTypeBoolean,"straight",&p);
 A->paramDefine(s,kOfxParamTypeDouble,"analysis",&p);P->propSetDouble(p,kOfxParamPropDefault,0,0.0);
    A->paramDefine(s,kOfxParamTypeDouble,"radius",&p);P->propSetString(p,kOfxParamPropDoubleType,0,kOfxParamDoubleTypeX);P->propSetString(p,kOfxParamPropDefaultCoordinateSystem,0,kOfxParamCoordinatesNormalised);P->propSetDouble(p,kOfxParamPropDefault,0,0.02);P->propSetDouble(p,kOfxParamPropDisplayMin,0,0);P->propSetDouble(p,kOfxParamPropDisplayMax,0,100);
    return kOfxStatOK;}
  if(!strcmp(a,kOfxActionCreateInstance)){created++;E->getPropertySet(e,&p);P->propSetPointer(p,kOfxPropInstanceData,0,calloc(1,sizeof(S)));return kOfxStatOK;}
  if(!strcmp(a,kOfxActionInstanceChanged)){char*n=0;P->propGetString(in,kOfxPropName,0,&n);if(n&&!strcmp(n,"bake")){st(e)->baked=1;OfxParamHandle q;E->getParamSet(e,&s);A->paramGetHandle(s,"analysis",&q,0);A->paramSetValue(q,0.75);}return kOfxStatOK;}
  if(!strcmp(a,kOfxImageEffectActionGetClipPreferences)&&ival(e,"straight")){P->propSetString(out,kOfxImageEffectPropPreMultiplication,0,kOfxImageUnPreMultiplied);return kOfxStatOK;}
  if(!strcmp(a,kOfxImageEffectActionRender)){double t;OfxRectI w,b;OfxPropertySetHandle o;OfxImageClipHandle c;void*d;int row;S*x=st(e);x->renders++;
    float px[4]={x->baked,dbl(e,"analysis"),created/100.f,1}; if(ival(e,"straight")){px[0]=px[1]=px[2]=.8f;px[3]=.5f;}
    P->propGetDouble(in,kOfxPropTime,0,&t);P->propGetIntN(in,kOfxImageEffectPropRenderWindow,4,&w.x1);E->clipGetHandle(e,"Output",&c,0);
    if(E->clipGetImage(c,t,0,&o)!=kOfxStatOK)return kOfxStatFailed;P->propGetPointer(o,kOfxImagePropData,0,&d);P->propGetInt(o,kOfxImagePropRowBytes,0,&row);P->propGetIntN(o,kOfxImagePropBounds,4,&b.x1);
    for(int y=w.y1;y<w.y2;y++)for(int q=w.x1;q<w.x2;q++)memcpy((char*)d+(long)(y-b.y1)*row+16*(q-b.x1),px,16);E->clipReleaseImage(o);return kOfxStatOK;}
  return kOfxStatReplyDefault;}
static void setHost(OfxHost*h){H=h;}
static OfxPlugin plug={kOfxImageEffectPluginApi,1,"test.review.state",1,0,setHost,entry};
OfxExport int OfxGetNumberOfPlugins(void){return 1;}
OfxExport OfxPlugin*OfxGetPlugin(int n){return n?0:&plug;}
