// Two processes: a named pipe the way Qt's QLocalServer uses it, with
// completion routines, and named objects and memory seen from both sides.
#include "win.h"
struct Overlapped { U64 internal, high, offset; HANDLE event; };
typedef void (*Routine)(DWORD, DWORD, Overlapped *);
struct Info { HANDLE process, thread; DWORD pid, tid; };
IMP HANDLE __stdcall CreateNamedPipeW(const wchar_t *, DWORD, DWORD, DWORD, DWORD, DWORD, DWORD, void *);
IMP int __stdcall ConnectNamedPipe(HANDLE, Overlapped *);
IMP HANDLE __stdcall CreateFileW(const wchar_t *, DWORD, DWORD, void *, DWORD, DWORD, HANDLE);
IMP int __stdcall ReadFileEx(HANDLE, void *, DWORD, Overlapped *, Routine);
IMP int __stdcall WriteFileEx(HANDLE, const void *, DWORD, Overlapped *, Routine);
IMP int __stdcall CancelIoEx(HANDLE, Overlapped *);
IMP HANDLE __stdcall CreateFileMappingW(HANDLE, void *, DWORD, DWORD, DWORD, const wchar_t *);
IMP void *__stdcall MapViewOfFile(HANDLE, DWORD, DWORD, DWORD, U64);
IMP int __stdcall CreateProcessW(const wchar_t *, wchar_t *, void *, void *, int, DWORD, void *, const wchar_t *, void *, Info *);
IMP const wchar_t *__stdcall GetCommandLineW();
IMP DWORD __stdcall GetModuleFileNameW(void *, wchar_t *, DWORD);
IMP int __stdcall GetExitCodeProcess(HANDLE, DWORD *);

static const wchar_t *PIPE = L"\\\\.\\pipe\\intoxicated test";
static DWORD error, bytes, calls, on_thread;
static Overlapped *which;
static void done(DWORD e, DWORD n, Overlapped *o) { error = e; bytes = n; which = o; calls++; }
static bool until(DWORD n) { for (int i = 0; i < 100 && calls < n; i++) SleepEx(50, 1); return calls == n; }
static bool same(const char *a, const char *b, int n) { while (n--) if (*a++ != *b++) return false; return true; }

static int child() {
    int *m = (int *)MapViewOfFile(CreateFileMappingW((HANDLE)-1, 0, 4, 0, 4096, L"intoxicated memory"), 2, 0, 0, 0);
    if (!m || m[0] != 41) return 10;
    m[0]++;
    HANDLE mutex = CreateMutexW(0, 0, L"intoxicated mutex");
    if (GetLastError() != 183) return 11;
    if (WaitForSingleObject(mutex, 50) != 0x102) return 12;
    SetEvent(CreateEventW(0, 0, 0, L"intoxicated event"));
    if (WaitForSingleObject(mutex, 5000) != 0) return 13;
    HANDLE p = CreateFileW(PIPE, 0xc0000000, 0, 0, 3, 0x40000000, 0);
    if (p == (HANDLE)-1) return 14;
    Overlapped o = {}; o.event = (HANDLE)0xdeadbeef;
    if (!WriteFileEx(p, "hello", 5, &o, done) || !until(1) || error || bytes != 5) return 15;
    char b[8];
    if (!ReadFileEx(p, b, 8, &o, done) || !until(2) || bytes != 3 || !same(b, "yes", 3)) return 16;
    return 7; // Still owns the mutex.
}

extern "C" void start() {
    const wchar_t *c = GetCommandLineW();
    while (*c) c++;
    if (c[-1] == '!') ExitProcess(child());
    HANDLE map = CreateFileMappingW((HANDLE)-1, 0, 4, 0, 4096, L"intoxicated memory");
    int *m = (int *)MapViewOfFile(map, 2, 0, 0, 0);
    check(GetLastError() != 183 && m && m[0] == 0, "named memory starts empty");
    m[0] = 41;
    HANDLE mutex = CreateMutexW(0, 1, L"intoxicated mutex"), event = CreateEventW(0, 0, 0, L"intoxicated event");
    HANDLE p = CreateNamedPipeW(PIPE, 0x40080003, 0, 255, 0, 0, 3000, 0);
    Overlapped co = {}; co.event = CreateEventW(0, 1, 0, 0);
    check(p != (HANDLE)-1 && !ConnectNamedPipe(p, &co) && GetLastError() == 997, "a pipe waits for a client");
    wchar_t exe[300], line[8] = L"x !";
    GetModuleFileNameW(0, exe, 300);
    Info i = {};
    char si[104] = {}; si[0] = 104;
    check(CreateProcessW(exe, line, 0, 0, 0, 0, 0, 0, si, &i), "a second process starts");
    check(WaitForSingleObject(event, 10000) == 0, "an event set there is seen here");
    check(m[0] == 42, "memory changed there is seen here");
    ReleaseMutex(mutex);
    check(WaitForSingleObject(co.event, 5000) == 0, "the client connects");
    char b[16];
    Overlapped o = {}; o.event = (HANDLE)0xdeadbeef;
    check(ReadFileEx(p, b, 16, &o, done), "ReadFileEx starts");
    SleepEx(100, 0);
    check(calls == 0, "nothing is reported outside alertable waits");
    check(until(1) && !error && bytes == 5 && which == &o && same(b, "hello", 5), "the routine gets the message");
    check(WriteFileEx(p, "yes", 3, &o, done) && until(2) && bytes == 3, "WriteFileEx");
    DWORD code = 0;
    WaitForSingleObject(i.process, 10000); GetExitCodeProcess(i.process, &code);
    if (code != 7) { say("child said "); char d[3] = {(char)('0' + code / 10), (char)('0' + code % 10), '\n'}; DWORD n; WriteFile(GetStdHandle(-11), d, 3, &n, 0); }
    check(code == 7, "the second process agrees");
    check(WaitForSingleObject(mutex, 1000) == 0x80, "its mutex is abandoned");
    check(ReadFileEx(p, b, 16, &o, done) ? until(3) && error == 109 : GetLastError() == 109, "a gone client is a broken pipe");
    ExitProcess(failures);
}
