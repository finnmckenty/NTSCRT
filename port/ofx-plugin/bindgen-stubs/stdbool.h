// Stub for bindgen runs on machines without libc's stdbool.h (e.g. the
// libclang.py wheel). Clang itself defines _Bool.
#ifndef __stdbool_h_stub
#define __stdbool_h_stub
#define bool _Bool
#define true 1
#define false 0
#endif
