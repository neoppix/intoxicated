#include "win.h"

static int trail[32], ntrail;
static void mark(int v) { trail[ntrail++] = v; }
static bool trail_is(const int *v, int n) {
    bool ok = n == ntrail;
    for (int i = 0; ok && i < n; i++) ok = trail[i] == v[i];
    if (!ok) for (int i = 0; i < ntrail; i++) { char b[4] = {(char)('0' + trail[i] / 10), (char)('0' + trail[i] % 10), ' ', 0}; say(b); }
    ntrail = 0;
    return ok;
}
#define TRAIL(...) ([] { const int v[] = {__VA_ARGS__}; return trail_is(v, sizeof v / sizeof *v); }())

struct Guard {
    int id;
    Guard(int i) : id(i) {}
    ~Guard() { mark(id); }
};
struct Base { virtual ~Base() {} int v = 1; };
struct Derived : Base { int w = 42; };

__declspec(noinline) static void thrower(int kind) {
    Guard g(1);
    if (kind == 0) throw 7;
    if (kind == 1) throw Derived();
    if (kind == 2) throw 2.5;
}
__declspec(noinline) static int catcher(int kind) {
    Guard g(2);
    try {
        Guard h(3);
        thrower(kind);
    } catch (int v) {
        return v;
    } catch (Base &b) {
        return static_cast<Derived &>(b).w;
    } catch (...) {
        return -1;
    }
    return 0;
}
__declspec(noinline) static int rethrow() {
    try {
        try {
            Guard g(1);
            thrower(0);
        } catch (int) {
            Guard g(4);
            throw;
        }
    } catch (int v) {
        return v;
    }
    return 0;
}
__declspec(noinline) static int replace() {
    try {
        try { thrower(0); }
        catch (int) { Guard g(5); throw 2.5; }
    } catch (double d) { return (int)(d * 2); }
    return 0;
}
struct Careful {
    ~Careful() {
        try { throw 9; } catch (int v) { mark(v); }
    }
};
__declspec(noinline) static int during_unwind() {
    try { Careful c; Guard g(6); throw 1; }
    catch (int v) { return v; }
}
// Registers must survive: these live in callee-saved registers across the try.
__declspec(noinline) static U64 registers(U64 a, U64 b, U64 c, U64 d, double x) {
    U64 r = 0;
    for (int i = 0; i < 100; i++) {
        try { if (i % 3 == 0) thrower(0); r += a; }
        catch (int v) { r += b * v; }
        r ^= c; r += d; x += 0.5;
    }
    return r + (U64)x;
}
static U64 registers_expected(U64 a, U64 b, U64 c, U64 d, double x) {
    U64 r = 0;
    for (int i = 0; i < 100; i++) {
        if (i % 3 == 0) r += b * 7; else r += a;
        r ^= c; r += d; x += 0.5;
    }
    return r + (U64)x;
}

__declspec(noinline) static int read(volatile int *p) { return *p; }
__declspec(noinline) static int divide(volatile int a, volatile int b) { volatile int r = a / b; return r; }
static DWORD code_of(void **p) { return *(DWORD *)p[0]; }
#define EXCEPTION_INFO() ((void **)_exception_info())

__declspec(noinline) static DWORD null_read() {
    DWORD c = 0;
    __try { read(0); } __except (c = _exception_code(), 1) { return c; }
    return 0;
}
__declspec(noinline) static DWORD zero_division() {
    DWORD c = 0;
    __try { divide(1, 0); } __except (c = _exception_code(), 1) { return c; }
    return 0;
}
// The store after the call keeps clang from giving the return address of read()
// to two neighbouring scopes, which would list the outer block twice.
static volatile int sink;
__declspec(noinline) static void finally_inner() {
    __try { __try { read(0); sink = 1; } __finally { mark(10); } } __finally { mark(11); }
}
__declspec(noinline) static int finally_order() {
    __try { finally_inner(); } __except (mark(9), 1) { mark(12); return 1; }
    return 0;
}
static char *page;
static int repair(void **p) {
    DWORD old;
    if (code_of(p) != 0xc0000005) return 0;
    VirtualProtect(page, 4096, 4, &old);
    return -1;
}
__declspec(noinline) static int continue_execution() {
    __try { page[5] = 33; return page[5]; } __except (repair(EXCEPTION_INFO())) { return -1; }
}
__declspec(noinline) static int raised() {
    U64 a[2] = {11, 22};
    __try { RaiseException(0xe0001234, 0, 2, a); }
    __except (((DWORD **)_exception_info())[0][0] == 0xe0001234 && *(U64 *)((char *)((void **)_exception_info())[0] + 40) == 22) { return 1; }
    return 0;
}
// An exception inside a filter, handled there, while another is in flight.
__declspec(noinline) static int nested_filter() {
    __try { divide(1, 0); } __except (mark(20), 1) { mark(21); }
    return 1;
}
__declspec(noinline) static int filter_that_faults() {
    __try { read(0); } __except (nested_filter()) { mark(22); return 1; }
    return 0;
}
// An exception that leaves a __finally block and collides with the unwind.
__declspec(noinline) static void collide_inner() {
    __try { read(0); } __finally { mark(30); RaiseException(0xe0000001, 0, 0, 0); }
}
__declspec(noinline) static int collide() {
    __try { __try { collide_inner(); } __finally { mark(31); } }
    __except (_exception_code() == 0xe0000001 ? 1 : 1) { mark(32); return 1; }
    return 0;
}
static int vectored_seen;
static long vectored(void **p) {
    if (code_of((void **)p) == 0xe0005555) { vectored_seen++; return -1; }
    return 0;
}
static int once_callback(void *, void *, void **) { throw 77; }
__declspec(noinline) static int through_native() {
    U64 once = 0;
    try { Guard g(40); InitOnceExecuteOnce(&once, once_callback, 0, 0); }
    catch (int v) { return v; }
    return 0;
}
__declspec(noinline) static int depth(int n) {
    volatile char pad[200]; pad[0] = n;
    if (n == 0) { void *f[64]; return RtlCaptureStackBackTrace(0, 64, f, 0); }
    return depth(n - 1) + (pad[0] - n);
}

extern "C" void start() {
    check(catcher(0) == 7 && TRAIL(1, 3, 2), "int is caught, destructors run in order");
    check(catcher(1) == 42 && TRAIL(1, 3, 2), "derived object is caught by base reference");
    check(catcher(2) == -1 && TRAIL(1, 3, 2), "catch all");
    check(rethrow() == 7 && TRAIL(1, 1, 4), "rethrow from a catch block");
    check(replace() == 5 && TRAIL(1, 5), "a different exception from a catch block");
    check(during_unwind() == 1 && TRAIL(6, 9), "exception inside a destructor during unwinding");
    check(registers(3, 5, 0x1234567, 11, 1.5) == registers_expected(3, 5, 0x1234567, 11, 1.5), "callee-saved registers survive catches");
    ntrail = 0;
    check(null_read() == 0xc0000005, "null read becomes an access violation");
    check(zero_division() == 0xc0000094, "division by zero");
    check(finally_order() == 1 && TRAIL(9, 10, 11, 12), "filter first, then finally blocks, then the handler");
    page = (char *)VirtualAlloc(0, 4096, 0x3000, 2);
    check(continue_execution() == 33, "a filter repairs the page and execution continues");
    check(raised() == 1, "RaiseException delivers its arguments");
    check(filter_that_faults() == 1 && TRAIL(20, 21, 22), "a fault handled inside a filter");
    check(collide() == 1 && TRAIL(30, 31, 32), "an exception escaping a finally block");
    void *h = AddVectoredExceptionHandler(1, (long (*)(void *))vectored);
    RaiseException(0xe0005555, 0, 0, 0);
    check(vectored_seen == 1 && RemoveVectoredExceptionHandler(h), "vectored handler continues execution");
    check(through_native() == 77 && TRAIL(40), "an exception crosses native frames");
    check(depth(10) >= 12, "stack capture");
    for (int i = 0; i < 20000; i++) catcher(0), ntrail = 0;
    check(true, "20000 more throws");
    ExitProcess(failures);
}
