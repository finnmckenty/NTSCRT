#pragma once
#include <stdint.h>
#include <stdbool.h>

#ifdef __cplusplus
extern "C" {
#endif

// Only borrowed for one action. The host owns all image and parameter handles.
typedef struct {
    void *instance;
    double time, fps, scale;
    int32_t index, revision;
    bool temporal;
} NTSRequest;

enum { NTSFloat, NTSInteger, NTSChoice, NTSToggle };
const char *ntsBinaryPath(void);
bool ntsDefine(void *builder, const char *id, const char *label, const char *group,
               const char *hint, int32_t kind, double min, double max, double initial,
               const char *choices, bool preset, bool hidden);
double ntsValue(void *instance, const char *id, double time);
void ntsSetValue(void *instance, const char *id, double value);
void ntsHide(void *instance, const char *id, bool hidden);
bool ntsEarlier(void *instance, double time, int32_t width, int32_t height, uint8_t *bgra);
bool ntsAborted(void *instance);

// Swift entry points. No Metal device is required to scan or instantiate.
bool ntsDescribe(const char *stage, void *builder);
void *ntsCreate(const char *stage);
void ntsDestroy(void *renderer);
void ntsChanged(void *renderer, void *instance, const char *id, double time, bool user);
int32_t ntsLookback(void *renderer, const NTSRequest *request);
bool ntsRender(void *renderer, const NTSRequest *request, int32_t width, int32_t height, uint8_t *bgra);

#ifdef __cplusplus
}
#endif
