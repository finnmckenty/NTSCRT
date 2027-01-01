// Minimal, headless OpenFX host. Only call the public plug-in API, just as a
// host would after discovering the binary inside an installed .ofx.bundle.
#include <ofxImageEffect.h>
#include <dlfcn.h>
#include <algorithm>
#include <cmath>
#include <cstdarg>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <map>
#include <string>
#include <string_view>
#include <type_traits>
#include <variant>
#include <vector>

static void check(bool ok, std::string_view message) {
    if (!ok) {
        std::fprintf(stderr, "OFX test failed: %.*s\n", int(message.size()), message.data());
        std::exit(1);
    }
}

using Value = std::variant<int, double, void *, std::string>;
struct OfxPropertySetStruct : std::map<std::string, std::vector<Value>> {
    bool has(const char *key, const Value &value) const {
        auto it = find(key);
        return it != end() && std::count(it->second.begin(), it->second.end(), value);
    }
};
using Props = OfxPropertySetStruct;

template<class T>
static OfxStatus put(Props *p, const char *name, int i, T value) {
    auto &values = (*p)[name];
    if (i < 0) return kOfxStatErrBadIndex;
    if (size_t(i) >= values.size()) values.resize(i + 1);
    values[i] = value;
    return kOfxStatOK;
}

template<class T>
static OfxStatus get(Props *p, const char *name, int i, T *out) {
    auto it = p->find(name);
    if (it == p->end()) return kOfxStatErrUnknown;
    if (size_t(i) >= it->second.size()) return kOfxStatErrBadIndex;
    using Storage = std::conditional_t<std::is_same_v<T, char *>, std::string, T>;
    auto *value = std::get_if<Storage>(&it->second[i]);
    if (!value) return kOfxStatErrValue;
    if constexpr (std::is_same_v<T, char *>) *out = value->data();
    else *out = *value;
    return kOfxStatOK;
}

template<class T>
static OfxStatus putN(Props *p, const char *name, int n, const T *values) {
    (*p)[name].assign(values, values + n);
    return kOfxStatOK;
}

template<class T>
static OfxStatus getN(Props *p, const char *name, int n, T *out) {
    for (int i = 0; i < n; ++i) {
        OfxStatus status = get(p, name, i, out + i);
        if (status != kOfxStatOK) return status;
    }
    return kOfxStatOK;
}

static OfxPropertySuiteV1 properties = {
    put, put, put, put, putN, putN, putN, putN,
    get, get, get, get, getN, getN, getN, getN,
    [](Props *p, const char *name) { p->erase(name); return kOfxStatOK; },
    [](Props *p, const char *name, int *count) {
        if (!p->count(name)) return kOfxStatErrUnknown;
        *count = int(p->at(name).size());
        return kOfxStatOK;
    }
};

struct OfxParamStruct {
    Props properties;
    std::string type;
    std::map<double, Value> keys;
};
struct OfxParamSetStruct : std::map<std::string, OfxParamStruct> {};
struct OfxImageClipStruct {
    Props properties, image;
    std::map<double, void *> overrides;
    std::vector<double> fetched;
    OfxStatus failure = kOfxStatOK;
};
struct OfxImageEffectStruct {
    Props properties;
    OfxParamSetStruct params;
    std::map<std::string, OfxImageClipStruct> clips;
};

// The test controls have stepped keys. Unkeyed controls use descriptor defaults.
static OfxStatus readParam(OfxParamHandle p, double time, ...) {
    auto key = p->keys.upper_bound(time);
    auto &v = key == p->keys.begin() ? p->properties.at(kOfxParamPropDefault).at(0) : std::prev(key)->second;
    va_list args;
    va_start(args, time);
    if (p->type == kOfxParamTypeDouble) *va_arg(args, double *) = std::get<double>(v);
    else *va_arg(args, int *) = std::get<int>(v);
    va_end(args);
    return kOfxStatOK;
}

static OfxStatus writeParam(OfxParamHandle p, ...) {
    va_list args;
    va_start(args, p);
    if (p->type == kOfxParamTypeDouble) p->keys[0] = va_arg(args, double);
    else p->keys[0] = va_arg(args, int);
    va_end(args);
    return kOfxStatOK;
}

static OfxParameterSuiteV1 parameters = [] {
    OfxParameterSuiteV1 s{};
    s.paramDefine = [](OfxParamSetHandle set, const char *type, const char *name, Props **p) {
        check(set->count(name) == 0, std::string("duplicate parameter ") + name);
        auto &param = (*set)[name];
        param.type = type;
        if (p) *p = &param.properties;
        return kOfxStatOK;
    };
    s.paramGetHandle = [](OfxParamSetHandle set, const char *name, OfxParamHandle *out, Props **p) {
        if (!set->count(name)) return kOfxStatErrUnknown;
        *out = &set->at(name);
        if (p) *p = &(*out)->properties;
        return kOfxStatOK;
    };
    s.paramGetPropertySet = [](OfxParamHandle param, Props **p) { *p = &param->properties; return kOfxStatOK; };
    s.paramGetValueAtTime = readParam;
    s.paramSetValue = writeParam;
    return s;
}();

constexpr int X = 11, Y = -7, W = 672, H = 378;
constexpr double start = 100.0, end = 160.0;
static int outstanding = 0;
static OfxImageEffectSuiteV1 effects = [] {
    OfxImageEffectSuiteV1 s{};
    s.getPropertySet = [](OfxImageEffectHandle e, Props **p) { *p = &e->properties; return kOfxStatOK; };
    s.getParamSet = [](OfxImageEffectHandle e, OfxParamSetHandle *p) { *p = &e->params; return kOfxStatOK; };
    s.clipDefine = [](OfxImageEffectHandle e, const char *name, Props **p) {
        check(e->clips.count(name) == 0, std::string("duplicate clip ") + name);
        auto &clip = e->clips[name];
        if (p) *p = &clip.properties;
        return kOfxStatOK;
    };
    s.clipGetHandle = [](OfxImageEffectHandle e, const char *name, OfxImageClipHandle *out, Props **p) {
        if (!e->clips.count(name)) return kOfxStatErrUnknown;
        *out = &e->clips.at(name);
        if (p) *p = &(*out)->properties;
        return kOfxStatOK;
    };
    s.clipGetPropertySet = [](OfxImageClipHandle clip, Props **p) { *p = &clip->properties; return kOfxStatOK; };
    s.clipGetImage = [](OfxImageClipHandle clip, double t, const OfxRectD *, Props **out) {
        if (clip->failure != kOfxStatOK) return clip->failure;
        if (t < start || t > end) return kOfxStatFailed;
        clip->fetched.push_back(t);
        *out = new Props(clip->image);
        if (clip->overrides.count(t)) (**out)[kOfxImagePropData] = {clip->overrides.at(t)};
        ++outstanding;
        return kOfxStatOK;
    };
    s.clipReleaseImage = [](Props *p) { delete p; --outstanding; return kOfxStatOK; };
    s.clipGetRegionOfDefinition = [](OfxImageClipHandle, double, OfxRectD *r) {
        *r = {X, Y, X+W, Y+H};
        return kOfxStatOK;
    };
    s.abort = [](OfxImageEffectHandle) { return 0; };
    return s;
}();

static const void *fetchSuite(Props *, const char *name, int version) {
    if (version != 1) return nullptr;
    if (!std::strcmp(name, kOfxPropertySuite)) return &properties;
    if (!std::strcmp(name, kOfxParameterSuite)) return &parameters;
    if (!std::strcmp(name, kOfxImageEffectSuite)) return &effects;
    return nullptr;
}

// Opposite strides, non-zero origin and padding on each row catch accidental
// assumptions that all host images share a single tightly packed layout.
template<class T>
struct Image {
    static constexpr int pitch = (W + 5) * 4;
    static constexpr bool fp = std::is_same_v<T, float>;
    static constexpr T sentinel = fp ? 33 : 211;
    std::vector<T> data = std::vector<T>(pitch * H, sentinel);
    bool reversed;
    T *row(int y) { return data.data() + (reversed ? H-1-y : y) * pitch; }

    Image(OfxImageClipStruct &clip, bool input) : reversed(input == fp) {
        auto &p = clip.properties;
        p[kOfxImageEffectPropPixelDepth] = {fp ? kOfxBitDepthFloat : kOfxBitDepthByte};
        p[kOfxImageEffectPropComponents] = {kOfxImageComponentRGBA};
        p[kOfxImageEffectPropPreMultiplication] = {fp ? kOfxImageUnPreMultiplied : kOfxImagePreMultiplied};
        p[kOfxImageEffectPropFrameRate] = {30.0};
        p[kOfxImageEffectPropFrameRange] = {start, end};
        p[kOfxImageClipPropConnected] = {1};
        auto &image = clip.image = p;
        image[kOfxImagePropBounds] = image[kOfxImagePropRegionOfDefinition] = {X, Y, X+W, Y+H};
        image[kOfxImagePropData] = {static_cast<void *>(row(0))};
        image[kOfxImagePropRowBytes] = {pitch * int(sizeof(T)) * (reversed ? -1 : 1)};
        if (!input) return;
        for (int y = 0; y < H; ++y) {
            for (int x = 0; x < W; ++x) {
                auto *rgba = row(y) + x * 4;
                float alpha = x == 0 ? 0 : x < 50 ? 0.33f : 1;
                float n = fp ? 1 : 255 * alpha;
                rgba[0] = T(n * x / (W - 1));
                rgba[1] = T(n * y / (H - 1));
                rgba[2] = T(n * (((x/5 + y/6) & 1) ? 0.2 : 0.8));
                rgba[3] = T(fp ? alpha : n);
            }
        }
        if constexpr (fp) { row(20)[80] = 1.45f; row(23)[85] = -0.17f; }
    }
};

struct Test {
    std::string id;
    Value change;
    std::string preset;
};

template<class T>
static void exercise(OfxPlugin &plugin, OfxImageEffectStruct instance, const Test &test) {
    auto &source = instance.clips.at(kOfxImageEffectSimpleSourceClipName);
    Image<T> input(source, true), output(instance.clips.at(kOfxImageEffectOutputClipName), false);
    const auto original = input.data;
    auto action = [&](const char *name, Props *args = nullptr, Props *out = nullptr) {
        auto status = plugin.mainEntry(name, &instance, args, out);
        check(status == kOfxStatOK || (out && status == kOfxStatReplyDefault),
              std::string(name) + " returned " + std::to_string(status));
    };
    action(kOfxActionCreateInstance);
    Props args;
    args[kOfxImageEffectPropRenderScale] = {1.0, 1.0};
    args[kOfxImageEffectPropFieldToRender] = {kOfxImageFieldNone};
    auto render = [&](double t, int inset = 0) {
        args[kOfxPropTime] = {t};
        args[kOfxImageEffectPropRenderWindow] = {X+inset, Y+inset, X+W-inset, Y+H-inset};
        Props ranges;
        ranges["OfxImageClipPropFrameRange_Source"] = {t, t};
        action(kOfxImageEffectActionGetFramesNeeded, &args, &ranges);
        auto &needed = ranges.at("OfxImageClipPropFrameRange_Source");
        source.fetched.clear();
        std::fill(output.data.begin(), output.data.end(), output.sentinel);
        action(kOfxImageEffectActionRender, &args);
        check(outstanding == 0, "unbalanced image releases");
        check(input.data == original, "source buffer modified");
        for (double time : source.fetched) {
            bool declared = false;
            for (size_t i = 0; i+1 < needed.size(); i += 2)
                declared |= time >= std::get<double>(needed[i]) && time <= std::get<double>(needed[i+1]);
            check(declared, "fetched a frame outside GetFramesNeeded");
        }
        for (int y = 0; y < H; ++y) {
            for (int i = 0; i < output.pitch; ++i) {
                T v = output.row(y)[i];
                if (i < 4*inset || i >= 4*(W-inset) || y < inset || y >= H-inset)
                    check(v == output.sentinel, "wrote outside render window");
                else if (i % 4 == 3)
                    check(v == input.row(y)[i], "alpha changed");
                else if constexpr (output.fp)
                    check(std::isfinite(v) && v != output.sentinel, "missing or nonfinite output");
                else
                    check(v <= input.row(y)[i | 3], "invalid premultiplied output");
            }
        }
    };
    render(start+2);
    auto baseline = output.data;
    double dx = 0, dy = 0, delta = 0;
    for (int y = 0; y < H; ++y) {
        for (int x = 0; x < W; ++x) {
            dx += output.row(y)[x*4] * (x < W/2 ? -1 : 1);
            dy += output.row(y)[x*4+1] * (y < H/2 ? -1 : 1);
            delta += std::abs(output.row(y)[x*4+2] - input.row(y)[x*4+2]);
        }
    }
    check(dx > 0 && dy > 0, "blank image, reversed rows or swapped channels");
    check(delta > 0, "no effect on checkerboard");

    // Two nodes of one type can coexist. Creating, bypassing and deleting
    // a second node must not replace the first node's parameter handles.
    if constexpr (output.fp) {
        auto second = instance;
        second.properties.erase(kOfxPropInstanceData);
        second.params.at("mix").keys[0] = 0.0;
        check(plugin.mainEntry(kOfxActionCreateInstance, &second, nullptr, nullptr) == kOfxStatOK, "second node");
        Props identity;
        check(plugin.mainEntry(kOfxImageEffectActionIsIdentity, &second, &args, &identity) == kOfxStatOK &&
              identity.has(kOfxPropName, "Source"), "bypassed node should be identity");
        render(start+2);
        check(output.data == baseline, "second node changed the first node");
        check(plugin.mainEntry(kOfxActionDestroyInstance, &second, nullptr, nullptr) == kOfxStatOK, "delete node");
    }

    if constexpr (output.fp) {
        auto &params = instance.params;
        auto &control = params.at(test.id);
        if (!test.preset.empty())
            check(control.properties.has(kOfxParamPropCacheInvalidation, kOfxParamInvalidateValueChangeToEnd),
                  "earlier key edits must invalidate later renders");
        Value change = test.change;
        if (test.id == "shader" && control.properties.at(kOfxParamPropDefault).front() == change)
            change = 0;
        if (control.type == kOfxParamTypeDouble && std::holds_alternative<int>(change))
            change = double(std::get<int>(change));
        control.keys[start+3] = change;
        render(start+3);
        auto changed = output.data;
        control.keys.clear();
        render(start+3);
        check(output.data != changed, "keyed " + test.id + " had no effect");
        render(start+2);
        check(output.data == baseline, "frame differs after seeking backward");
        params.at("mix").keys[start+2] = 0.5;
        render(start+2, 3);
        for (int y = 3; y < H-3; ++y) {
            for (int i = 12; i < 4*(W-3); ++i) {
                float midpoint = (input.row(y)[i] + baseline[y*output.pitch + i]) * 0.5f;
                check(std::abs(output.row(y)[i] - midpoint) < 1e-6f, "incorrect 50% Mix");
            }
        }
        params.at("mix").keys.clear();
        if (test.id == "shader") {
            // Load all seven shader chains from the bundled resources. Check
            // that a saved display choice exposes its own controls.
            const auto &options = control.properties.at(kOfxParamPropChoiceOption);
            check(options.size() == 7, "unexpected display list");
            for (int shader = 0; shader < int(options.size()); ++shader) {
                control.keys[0] = shader;
                args[kOfxPropType] = {kOfxTypeParameter};
                args[kOfxPropName] = {test.id};
                args[kOfxPropChangeReason] = {kOfxChangeUserEdited};
                action(kOfxActionInstanceChanged, &args);
                auto &sharp = params.at("crt_aperture_SHARPNESS_IMAGE").properties;
                check(sharp.has(kOfxParamPropSecret, int(shader != 0)), "wrong CRT controls visible");
                render(start+2);
            }
            control.keys.clear();
        }
        // A new upstream edit at t-1 must reach both the camera's held
        // 15 fps capture and the second field on a 30 fps VHS clip.
        if (params.count("both_fields") || params.count("frame_rate")) {
            if (params.count("both_fields")) params.at("both_fields").keys[0] = 1;
            else params.at("frame_rate").keys[0] = 15;
            render(start+3);
            auto held = output.data;
            auto edited = input;
            for (int y = 0; y < H; ++y)
                for (int x = 0; x < W; ++x) edited.row(y)[4*x] = 0;
            source.overrides[start+2] = edited.row(0);
            render(start+3);
            check(output.data != held, "ignored new pixels on the previous source frame");
            source.overrides.clear();
        }
        params.at("mix").keys[start+4] = 0.0;
        render(start+4, 9);
        for (int y = 9; y < H-9; ++y)
            check(std::equal(input.row(y)+36, input.row(y)+4*(W-9), output.row(y)+36),
                  "Mix 0 must preserve overrange and fractional values");
        if (!test.preset.empty()) {
            auto &picker = params.at(test.preset);
            picker.keys[0] = 1;
            args[kOfxPropType] = {kOfxTypeParameter};
            args[kOfxPropName] = {test.preset};
            args[kOfxPropChangeReason] = {kOfxChangeUserEdited};
            action(kOfxActionInstanceChanged, &args);
            check(picker.keys.at(0) == Value(0), "preset picker did not reset");
            check(!params.at(test.id).keys.empty(), "preset did not set " + test.id);
        }
    }
    source.failure = kOfxStatFailed;
    args[kOfxImageEffectPropRenderWindow] = {X, Y, X+W, Y+H};
    action(kOfxImageEffectActionRender, &args);
    for (int y = 0; y < H; ++y)
        check(std::all_of(output.row(y), output.row(y) + 4*W, [](T v){ return v == 0; }),
              "missing image should be transparent");
    source.failure = kOfxStatErrMemory;
    check(plugin.mainEntry(kOfxImageEffectActionRender, &instance, &args, nullptr) == kOfxStatErrMemory,
          "failed to propagate memory error");
    check(outstanding == 0, "leaked image on error path");
    action(kOfxActionDestroyInstance);
}

int main(int argc, char **argv) {
    check(argc == 2, "pass the path to the .ofx binary");
    auto *library = dlopen(argv[1], RTLD_NOW | RTLD_LOCAL);
    if (!library) { std::fprintf(stderr, "%s\n", dlerror()); return 1; }
    auto count = reinterpret_cast<decltype(&OfxGetNumberOfPlugins)>(dlsym(library, "OfxGetNumberOfPlugins"));
    auto plugin = reinterpret_cast<decltype(&OfxGetPlugin)>(dlsym(library, "OfxGetPlugin"));
    std::map<std::string, Test> expected = {
        {"crop", {"zoom", 1.6, ""}},
        {"digital", {"quality", 0.08, "format"}},
        {"downscale", {"width", 96, ""}},
        {"vcr", {"tape_wear", 0.95, "tape_preset"}},
        {"glitch", {"signal_strength", 0.3, "connection_preset"}},
        {"crt", {"shader", 1, ""}},
        {"screenloop", {"zoom", 0.55, ""}},
    };
    check(count && plugin && count() == int(expected.size()), "missing plug-in exports");
    Props props;
    props[kOfxPropName] = {"NTSCRT Test Host"};
    OfxHost host{&props, fetchSuite};
    for (int i = 0; i < count(); ++i) {
        auto *p = plugin(i);
        check(p && !std::strcmp(p->pluginApi, kOfxImageEffectPluginApi) && p->apiVersion == 1, "invalid API");
        std::string id(p->pluginIdentifier), prefix("academy.urm.ntscrt.");
        std::fprintf(stderr, "Testing %s\n", id.c_str());
        check(id.find(prefix) == 0 && expected.count(id.substr(prefix.size())), "duplicate or unexpected effect");
        auto test = expected.extract(id.substr(prefix.size()));
        for (bool temporal : {true, false}) {
            props[kOfxImageEffectPropTemporalClipAccess] = {int(temporal)};
            auto mode = temporal ? kOfxImageEffectContextFilter : kOfxImageEffectContextGeneral;
            p->setHost(&host);
            OfxImageEffectStruct e;
            check(p->mainEntry(kOfxActionLoad, nullptr, nullptr, nullptr) == kOfxStatOK, "load");
            check(p->mainEntry(kOfxActionDescribe, &e, nullptr, nullptr) == kOfxStatOK, "describe");
            auto &d = e.properties;
            check(d.has(kOfxImageEffectPropSupportedContexts, mode), "missing host context");
            for (auto depth : {kOfxBitDepthFloat, kOfxBitDepthByte})
                check(d.has(kOfxImageEffectPropSupportedPixelDepths, depth), "missing depth");
            Props context;
            context[kOfxImageEffectPropContext] = {mode};
            check(p->mainEntry(kOfxImageEffectActionDescribeInContext, &e, &context, nullptr) == kOfxStatOK,
                  "describe in context");
            d[kOfxImageEffectPropContext] = {mode};
            d[kOfxImageEffectPropFrameRate] = {30.0};
            if (temporal) exercise<float>(*p, e, test.mapped());
            else exercise<unsigned char>(*p, e, test.mapped());
            check(p->mainEntry(kOfxActionUnload, nullptr, nullptr, nullptr) == kOfxStatOK, "unload");
        }
    }
    std::puts("OFX host smoke tests passed");
}
