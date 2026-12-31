// OpenFX is a C ABI with variadic parameter access. Keep suites, host buffers
// and lifetimes here. Each instance owns exactly one Swift stage renderer.
#include "Bridge/Bridge.h"
#include <ofxImageEffect.h>
#include <algorithm>
#include <atomic>
#include <cmath>
#include <cstring>
#include <dlfcn.h>
#include <memory>
#include <mutex>
#include <string>
#include <unordered_map>
#include <vector>

namespace {
using Props = OfxPropertySetHandle;
using Effect = OfxImageEffectHandle;
OfxHost *host;
const OfxPropertySuiteV1 *prop;
const OfxImageEffectSuiteV1 *fx;
const OfxParameterSuiteV1 *params;
bool temporalHost;

struct Parameter {
    OfxParamHandle handle;
    int kind;
    double low, high, initial;
};

struct Instance {
    Effect effect;
    OfxImageClipHandle source, output;
    Props sourceProps;
    std::unordered_map<std::string, Parameter> controls;
    void *renderer = nullptr;
    std::atomic<int> revision{0};
    std::mutex renderLock;
    ~Instance() { if (renderer) ntsDestroy(renderer); }
};

struct Builder {
    OfxParamSetHandle set;
    Instance *instance = nullptr; // null when declaring the schema
    std::unordered_map<std::string, std::string> groups;
    Props page = nullptr;
    int child = 0;
    bool readsEarlierKeys = false;
};

const char *stringProp(Props p, const char *key) {
    char *s = nullptr;
    return p && prop->propGetString(p, key, 0, &s) == kOfxStatOK && s ? s : "";
}

double number(Props p, const char *key, double fallback) {
    double v;
    return p && prop->propGetDouble(p, key, 0, &v) == kOfxStatOK && std::isfinite(v) ? v : fallback;
}

void label(Props props, const char *text) {
    for (auto name : {kOfxPropLabel, kOfxPropShortLabel, kOfxPropLongLabel})
        prop->propSetString(props, name, 0, text);
}

OfxStatus describe(Props p, const char *name, bool temporal) {
    std::string title = std::string("NTSCRT ") + name;
    label(p, title.c_str());
    prop->propSetString(p, kOfxImageEffectPluginPropGrouping, 0, "NTSCRT");
    prop->propSetString(p, kOfxImageEffectPropSupportedContexts, 0, kOfxImageEffectContextFilter);
    prop->propSetString(p, kOfxImageEffectPropSupportedContexts, 1, kOfxImageEffectContextGeneral);
    prop->propSetString(p, kOfxImageEffectPropSupportedPixelDepths, 0, kOfxBitDepthFloat);
    prop->propSetString(p, kOfxImageEffectPropSupportedPixelDepths, 1, kOfxBitDepthByte);
    prop->propSetString(p, kOfxImageEffectPluginRenderThreadSafety, 0, kOfxImageEffectRenderInstanceSafe);
    prop->propSetInt(p, kOfxImageEffectPluginPropHostFrameThreading, 0, 0);
    prop->propSetInt(p, kOfxImageEffectPropSupportsTiles, 0, 0);
    prop->propSetInt(p, kOfxImageEffectPropSupportsMultiResolution, 0, 0);
    prop->propSetInt(p, kOfxImageEffectPropSupportsMultipleClipDepths, 0, 0);
    prop->propSetInt(p, kOfxImageEffectPropTemporalClipAccess, 0, temporal && temporalHost);
    return kOfxStatOK;
}

OfxStatus inContext(Effect effect, const char *stage, bool temporal) {
    for (auto clip : {kOfxImageEffectSimpleSourceClipName, kOfxImageEffectOutputClipName}) {
        Props p;
        if (fx->clipDefine(effect, clip, &p) != kOfxStatOK) return kOfxStatFailed;
        prop->propSetString(p, kOfxImageEffectPropSupportedComponents, 0, kOfxImageComponentRGBA);
        prop->propSetInt(p, kOfxImageEffectPropSupportsTiles, 0, 0);
        if (!strcmp(clip, kOfxImageEffectSimpleSourceClipName))
            prop->propSetInt(p, kOfxImageEffectPropTemporalClipAccess, 0, temporal && temporalHost);
    }
    Builder b{};
    b.readsEarlierKeys = !strcmp(stage, "digital") || !strcmp(stage, "vcr") || !strcmp(stage, "glitch");
    if (fx->getParamSet(effect, &b.set) != kOfxStatOK) return kOfxStatFailed;
    if (params->paramDefine(b.set, kOfxParamTypePage, "controls", &b.page) == kOfxStatOK)
        label(b.page, "Controls");
    return ntsDescribe(stage, &b) ? kOfxStatOK : kOfxStatFailed;
}

OfxStatus create(Effect effect, Props p, const char *stage) {
    auto i = std::make_unique<Instance>();
    i->effect = effect;
    Builder b{};
    b.instance = i.get();
    if (fx->getParamSet(effect, &b.set) != kOfxStatOK ||
        fx->clipGetHandle(effect, "Source", &i->source, &i->sourceProps) != kOfxStatOK ||
        fx->clipGetHandle(effect, "Output", &i->output, nullptr) != kOfxStatOK ||
        !ntsDescribe(stage, &b)) return kOfxStatFailed;
    i->renderer = ntsCreate(stage);
    if (!i->renderer || prop->propSetPointer(p, kOfxPropInstanceData, 0, i.get()) != kOfxStatOK)
        return kOfxStatFailed;
    ntsChanged(i->renderer, i.get(), "", 0, false);
    i.release();
    return kOfxStatOK;
}

// OFX addresses the bottom row first. A negative stride is legal. CrtCore
// takes tightly packed, top-down, straight BGRA8. Keep the original float
// pixels and coverage until final composition, including out-of-range RGB.
struct Image {
    Props props = nullptr;
    OfxStatus status;
    uint8_t *base = nullptr;
    int bounds[4]{}, stride = 0;
    bool floating = false, premult = false;
    Image(OfxImageClipHandle clip, double time) {
        status = fx->clipGetImage(clip, time, nullptr, &props);
        if (status != kOfxStatOK || !props) return;
        status = kOfxStatErrFormat;
        auto depth = stringProp(props, kOfxImageEffectPropPixelDepth);
        floating = !strcmp(depth, kOfxBitDepthFloat);
        void *data = nullptr;
        if ((!floating && strcmp(depth, kOfxBitDepthByte)) ||
            strcmp(stringProp(props, kOfxImageEffectPropComponents), kOfxImageComponentRGBA) ||
            prop->propGetPointer(props, kOfxImagePropData, 0, &data) ||
            prop->propGetIntN(props, kOfxImagePropBounds, 4, bounds) ||
            prop->propGetInt(props, kOfxImagePropRowBytes, 0, &stride)) return;
        auto width = int64_t(bounds[2]) - bounds[0], height = int64_t(bounds[3]) - bounds[1];
        if (width <= 0 || height <= 0 || width > 16384 || height > 16384 ||
            std::abs(int64_t(stride)) < width * (floating ? 16 : 4)) return;
        premult = !strcmp(stringProp(props, kOfxImageEffectPropPreMultiplication), kOfxImagePreMultiplied);
        base = static_cast<uint8_t *>(data);
        if (base) status = kOfxStatOK;
    }
    ~Image() { if (props) fx->clipReleaseImage(props); }
    Image(const Image &) = delete;
    int width() const { return bounds[2] - bounds[0]; }
    int height() const { return bounds[3] - bounds[1]; }
    uint8_t *row(int y) const { return base + ptrdiff_t(y - bounds[1]) * stride; }

    void clear(const int window[4]) const {
        int left = std::max(bounds[0], window[0]), right = std::min(bounds[2], window[2]);
        if (right <= left) return;
        int pixelBytes = floating ? 16 : 4;
        for (int y = std::max(bounds[1], window[1]); y < std::min(bounds[3], window[3]); ++y)
            memset(row(y) + (left - bounds[0]) * pixelBytes, 0, (right - left) * pixelBytes);
    }

    static uint8_t byte(float f) {
        return f > 0 ? (f >= 1 ? 255 : uint8_t(f * 255 + 0.5f)) : 0;
    }

    template<class T> void read(uint8_t *bgra) const {
        const float unit = floating ? 1.f : 1.f / 255;
        for (int y = bounds[3]; y > bounds[1];) {
            auto in = reinterpret_cast<const T *>(row(--y));
            for (int x = 0; x < width(); ++x, in += 4, bgra += 4) {
                float gain = premult ? (in[3] > 0 ? 1.f / in[3] : 0.f) : unit;
                bgra[0] = byte(in[2] * gain);
                bgra[1] = byte(in[1] * gain);
                bgra[2] = byte(in[0] * gain);
                bgra[3] = 255;
            }
        }
    }
    void read(uint8_t *bgra) const {
        if (floating) read<float>(bgra); else read<uint8_t>(bgra);
    }

    template<class T> void write(const Image &src, const int window[4], const uint8_t *bgra, float mix) {
        const int left = std::max({window[0], bounds[0], src.bounds[0]});
        const int right = std::min({window[2], bounds[2], src.bounds[2]});
        if (right <= left) return;
        for (int y = std::max({window[1], bounds[1], src.bounds[1]});
             y < std::min({window[3], bounds[3], src.bounds[3]}); ++y) {
            auto in = reinterpret_cast<const T *>(src.row(y)) + (left - src.bounds[0]) * 4;
            auto out = reinterpret_cast<T *>(row(y)) + (left - bounds[0]) * 4;
            if (mix == 0) {
                memmove(out, in, (right - left) * 4 * sizeof(T));
                continue;
            }
            auto wet = bgra + ((src.bounds[3] - 1 - y) * src.width() + left - src.bounds[0]) * 4;
            for (int x = left; x < right; ++x, wet += 4, in += 4, out += 4) {
                const float factor = src.premult ? in[3] / 255.f : (floating ? 1.f/255 : 1.f);
                for (int c = 0; c < 3; ++c) {
                    float value = (1 - mix) * in[c] + mix * (wet[2 - c] * factor);
                    out[c] = floating ? value : byte(value / 255);
                }
                out[3] = in[3];
            }
        }
    }
};

NTSRequest request(Instance &i, Props args, bool temporal) {
    double time = number(args, kOfxPropTime, 0);
    double start = number(i.sourceProps, kOfxImageEffectPropFrameRange, 0);
    if (std::abs(start) > 1e9) start = 0; // unbounded generators
    double fps = number(i.sourceProps, kOfxImageEffectPropFrameRate, 0);
    if (fps < 1 || fps > 1000) fps = 30;
    double scale = std::clamp(number(args, kOfxImageEffectPropRenderScale, 1), 0.001, 16.);
    int index = int(std::clamp(std::round(time - start), 0., 1e9));
    return {&i, time, fps, scale, index, i.revision.load(), temporal && temporalHost};
}

OfxStatus render(Instance &i, Props in, bool temporal) {
    std::lock_guard<std::mutex> lock(i.renderLock);
    NTSRequest r = request(i, in, temporal);
    Image src(i.source, r.time), dst(i.output, r.time);
    if (!dst.base) return dst.status;
    int window[4];
    if (prop->propGetIntN(in, kOfxImageEffectPropRenderWindow, 4, window)) return kOfxStatFailed;
    if (src.status == kOfxStatFailed) {
        dst.clear(window); // OFX defines missing source regions as transparent black.
        return kOfxStatOK;
    }
    if (!src.base) return src.status;
    if (dst.floating != src.floating) return kOfxStatErrFormat;
    if (src.bounds[0] > window[0] || src.bounds[1] > window[1] ||
        src.bounds[2] < window[2] || src.bounds[3] < window[3]) dst.clear(window);
    double mix = ntsValue(&i, "mix", r.time);
    std::vector<uint8_t> pixels;
    if (mix > 0) {
        if (ntsAborted(&i)) return kOfxStatOK;
        pixels.resize(size_t(src.width()) * src.height() * 4);
        src.read(pixels.data());
        if (!ntsRender(i.renderer, &r, src.width(), src.height(), pixels.data()))
            return ntsAborted(&i) ? kOfxStatOK : kOfxStatFailed;
        if (ntsAborted(&i)) return kOfxStatOK;
    }
    if (dst.floating) dst.write<float>(src, window, pixels.data(), mix);
    else dst.write<uint8_t>(src, window, pixels.data(), mix);
    return kOfxStatOK;
}

OfxStatus load() {
    if (!host) return kOfxStatErrMissingHostFeature;
    prop = static_cast<const OfxPropertySuiteV1 *>(host->fetchSuite(host->host, kOfxPropertySuite, 1));
    fx = static_cast<const OfxImageEffectSuiteV1 *>(host->fetchSuite(host->host, kOfxImageEffectSuite, 1));
    params = static_cast<const OfxParameterSuiteV1 *>(host->fetchSuite(host->host, kOfxParameterSuite, 1));
    if (!prop || !fx || !params) return kOfxStatErrMissingHostFeature;
    int enabled = 0;
    prop->propGetInt(host->host, kOfxImageEffectPropTemporalClipAccess, 0, &enabled);
    temporalHost = enabled != 0;
    return kOfxStatOK;
}

OfxStatus dispatch(const char *stage, const char *name, bool temporal, const char *action,
                   const void *handle, Props in, Props out) try {
    if (!strcmp(action, kOfxActionLoad)) return load();
    if (!strcmp(action, kOfxActionUnload)) return kOfxStatOK;
    if (!handle) return kOfxStatReplyDefault;
    auto effect = (Effect)handle;
    Props p;
    if (fx->getPropertySet(effect, &p) != kOfxStatOK) return kOfxStatErrBadHandle;
    if (!strcmp(action, kOfxActionDescribe)) return describe(p, name, temporal);
    if (!strcmp(action, kOfxImageEffectActionDescribeInContext)) return inContext(effect, stage, temporal);
    if (!strcmp(action, kOfxActionCreateInstance)) return create(effect, p, stage);
    if (!strcmp(action, kOfxImageEffectActionGetClipPreferences)) {
        prop->propSetInt(out, kOfxImageEffectFrameVarying, 0, strcmp(stage, "downscale") && strcmp(stage, "crop"));
        return kOfxStatOK;
    }

    void *data = nullptr;
    if (prop->propGetPointer(p, kOfxPropInstanceData, 0, &data) || !data) return kOfxStatReplyDefault;
    auto &i = *static_cast<Instance *>(data);
    if (!strcmp(action, kOfxActionDestroyInstance)) {
        prop->propSetPointer(p, kOfxPropInstanceData, 0, nullptr);
        delete &i;
        return kOfxStatOK;
    }
    if (!strcmp(action, kOfxActionInstanceChanged)) {
        const char *id = stringProp(in, kOfxPropName);
        bool user = !strcmp(stringProp(in, kOfxPropChangeReason), kOfxChangeUserEdited);
        if (strcmp(stringProp(in, kOfxPropChangeReason), kOfxChangeTime)) ++i.revision;
        ntsChanged(i.renderer, &i, id, number(in, kOfxPropTime, 0), user);
        return kOfxStatOK;
    }
    if (!strcmp(action, kOfxImageEffectActionGetFramesNeeded)) {
        auto r = request(i, in, temporal);
        int n = r.temporal && ntsValue(&i, "mix", r.time) != 0 ? ntsLookback(i.renderer, &r) : 0;
        double range[] = {r.time - n, r.time};
        return prop->propSetDoubleN(out, "OfxImageClipPropFrameRange_Source", 2, range);
    }
    if (!strcmp(action, kOfxImageEffectActionIsIdentity)) {
        double time = number(in, kOfxPropTime, 0);
        if (ntsValue(&i, "mix", time) == 0) {
            prop->propSetString(out, kOfxPropName, 0, "Source");
            prop->propSetDouble(out, kOfxPropTime, 0, time);
            return kOfxStatOK;
        }
    }
    if (!strcmp(action, kOfxImageEffectActionRender)) return render(i, in, temporal);
    return kOfxStatReplyDefault;
} catch (const std::bad_alloc &) {
    return kOfxStatErrMemory;
} catch (...) {
    return kOfxStatFailed;
}

void setHost(OfxHost *h) { host = h; }
#define STAGE(id, title, temporal) {kOfxImageEffectPluginApi, 1, "academy.urm.ntscrt." id, 1, 0, setHost, \
    [](const char *a, const void *h, Props in, Props out) { return dispatch(id, title, temporal, a, h, in, out); }}
OfxPlugin plugins[] = {
    STAGE("crop", "Crop", false),
    STAGE("digital", "Digital Video", true),
    STAGE("downscale", "Downscale", false),
    STAGE("vcr", "VCR", true),
    STAGE("glitch", "TV Glitch", false),
    STAGE("crt", "CRT", false),
    STAGE("screenloop", "Screen Loop", true)
};
} // namespace

extern "C" int OfxGetNumberOfPlugins() { return int(std::size(plugins)); }
extern "C" OfxPlugin *OfxGetPlugin(int n) {
    return n >= 0 && n < OfxGetNumberOfPlugins() ? &plugins[n] : nullptr;
}

const char *ntsBinaryPath() {
    Dl_info info{};
    return dladdr((const void *)ntsBinaryPath, &info) ? info.dli_fname : "";
}

bool ntsDefine(void *builder, const char *id, const char *title, const char *group, const char *hint,
               int32_t kind, double low, double high, double initial, const char *choices,
               bool preset, bool hidden) try {
    auto &b = *static_cast<Builder *>(builder);
    if (b.instance) {
        OfxParamHandle handle;
        if (params->paramGetHandle(b.set, id, &handle, nullptr)) return false;
        return b.instance->controls.emplace(id, Parameter{handle, kind, low, high, initial}).second;
    }
    if (*group && !b.groups.count(group)) {
        auto name = "section_" + std::to_string(b.groups.size());
        Props g;
        if (params->paramDefine(b.set, kOfxParamTypeGroup, name.c_str(), &g)) return false;
        label(g, group);
        prop->propSetInt(g, kOfxParamPropGroupOpen, 0, 0);
        b.groups.emplace(group, name);
    }
    static const char *types[] = {kOfxParamTypeDouble, kOfxParamTypeInteger, kOfxParamTypeChoice, kOfxParamTypeBoolean};
    Props p;
    if (params->paramDefine(b.set, types[kind], id, &p)) return false;
    label(p, title);
    if (*hint) prop->propSetString(p, kOfxParamPropHint, 0, hint);
    if (*group) prop->propSetString(p, kOfxParamPropParent, 0, b.groups.at(group).c_str());
    if (b.page) prop->propSetString(b.page, kOfxParamPropPageChild, b.child++, id);
    if (hidden) prop->propSetInt(p, kOfxParamPropSecret, 0, 1);
    if (preset) prop->propSetInt(p, kOfxParamPropAnimates, 0, 0);
    if (b.readsEarlierKeys && !preset && strcmp(id, "mix"))
        prop->propSetString(p, kOfxParamPropCacheInvalidation, 0, kOfxParamInvalidateValueChangeToEnd);
    if (kind == NTSFloat || kind == NTSInteger) {
        for (auto key : {kOfxParamPropMin, kOfxParamPropDisplayMin, kOfxParamPropMax, kOfxParamPropDisplayMax}) {
            double v = strstr(key, "Min") ? low : high;
            if (kind == NTSFloat) prop->propSetDouble(p, key, 0, v);
            else prop->propSetInt(p, key, 0, int(v));
        }
    } else if (kind == NTSChoice) {
        std::string options(choices);
        int n = 0;
        for (size_t start = 0;;) {
            auto end = options.find('\n', start);
            if (prop->propSetString(p, kOfxParamPropChoiceOption, n++, options.substr(start, end-start).c_str())) return false;
            if (end == std::string::npos) break;
            start = end+1;
        }
    }
    if (kind == NTSFloat) return prop->propSetDouble(p, kOfxParamPropDefault, 0, initial) == kOfxStatOK;
    return prop->propSetInt(p, kOfxParamPropDefault, 0, int(initial)) == kOfxStatOK;
} catch (...) {
    return false;
}

double ntsValue(void *instance, const char *id, double time) {
    auto &controls = static_cast<Instance *>(instance)->controls;
    auto it = controls.find(id);
    if (it == controls.end()) return 0;
    const auto &p = it->second;
    double value;
    if (p.kind == NTSFloat) {
        if (params->paramGetValueAtTime(p.handle, time, &value) || !std::isfinite(value)) return p.initial;
    } else {
        int v;
        if (params->paramGetValueAtTime(p.handle, time, &v)) return p.initial;
        value = v;
    }
    return std::clamp(value, p.low, p.high);
}

void ntsSetValue(void *instance, const char *id, double value) {
    auto &controls = static_cast<Instance *>(instance)->controls;
    auto it = controls.find(id);
    if (it == controls.end()) return;
    const auto &p = it->second;
    value = std::clamp(value, p.low, p.high);
    if (p.kind == NTSFloat) params->paramSetValue(p.handle, value);
    else params->paramSetValue(p.handle, int(std::round(value)));
}

void ntsHide(void *instance, const char *id, bool hidden) {
    auto &controls = static_cast<Instance *>(instance)->controls;
    auto it = controls.find(id);
    Props p;
    if (it != controls.end() && !params->paramGetPropertySet(it->second.handle, &p))
        prop->propSetInt(p, kOfxParamPropSecret, 0, hidden);
}

bool ntsAborted(void *instance) {
    return fx->abort && fx->abort(static_cast<Instance *>(instance)->effect);
}

bool ntsEarlier(void *instance, double time, int32_t width, int32_t height, uint8_t *bgra) {
    if (ntsAborted(instance)) return false;
    Image src(static_cast<Instance *>(instance)->source, time);
    if (!src.base || src.width() != width || src.height() != height) return false;
    src.read(bgra);
    return true;
}
