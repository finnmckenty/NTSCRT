// Stub for bindgen runs on machines without a compiler resource dir (the
// libclang Python wheel ships libclang.so but no builtin headers). Fills in
// what the OpenFX headers need from clang's own stddef.h.
#ifndef __stddef_h_stub
#define __stddef_h_stub

typedef __SIZE_TYPE__ size_t;
typedef __PTRDIFF_TYPE__ ptrdiff_t;

#ifndef _WCHAR_T_DEFINED
#define _WCHAR_T_DEFINED
typedef __WCHAR_TYPE__ wchar_t;
#endif

#ifndef NULL
#define NULL ((void *)0)
#endif

#define offsetof(t, m) __builtin_offsetof(t, m)

#endif
