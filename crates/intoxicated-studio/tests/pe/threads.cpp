#include "win.h"

static U64 srw, cs[5], cv, once;
static int counter, shared_ok = 1;
static thread_local int tls = 5;

static DWORD locker(void *p) {
    for (int i = 0; i < 100000; i++) {
        if (p) { AcquireSRWLockExclusive(&srw); counter++; ReleaseSRWLockExclusive(&srw); }
        else { EnterCriticalSection(cs); EnterCriticalSection(cs); counter++; LeaveCriticalSection(cs); LeaveCriticalSection(cs); }
    }
    return 0;
}
static int pair[2];
static DWORD mixed(void *p) {
    for (int i = 0; i < 50000; i++) {
        if (p) { AcquireSRWLockExclusive(&srw); pair[0]++; pair[1]++; ReleaseSRWLockExclusive(&srw); }
        else { AcquireSRWLockShared(&srw); if (pair[0] != pair[1]) shared_ok = 0; ReleaseSRWLockShared(&srw); }
    }
    return 0;
}
static void run(DWORD (*f)(void *), int n, bool alternate, bool arg) {
    HANDLE h[8];
    for (int i = 0; i < n; i++) h[i] = CreateThread(0, 0, f, (void *)(U64)(alternate ? i & 1 : arg), 0, 0);
    WaitForMultipleObjects(n, h, 1, -1);
    for (int i = 0; i < n; i++) CloseHandle(h[i]);
}
static int queue, produced, consumed;
static DWORD consumer(void *) {
    for (;;) {
        AcquireSRWLockExclusive(&srw);
        while (!queue && produced < 100000) SleepConditionVariableSRW(&cv, &srw, -1, 0);
        if (!queue) { ReleaseSRWLockExclusive(&srw); return 0; }
        queue--; consumed++;
        ReleaseSRWLockExclusive(&srw);
    }
}
static DWORD producer(void *) {
    for (int i = 0; i < 100000; i++) {
        AcquireSRWLockExclusive(&srw); queue++; produced++; ReleaseSRWLockExclusive(&srw);
        WakeConditionVariable(&cv);
    }
    WakeAllConditionVariable(&cv);
    return 0;
}
static DWORD tls_thread(void *) { int a = tls; tls = 9; return a * 10 + tls; }
static void nested_exit() { ExitThread(1234); }
static DWORD exits(void *) { nested_exit(); return 1; }
static HANDLE ping, pong;
static DWORD ponger(void *) { for (int i = 0; i < 20000; i++) { WaitForSingleObject(ping, -1); SetEvent(pong); } return 0; }
static DWORD abandons(void *m) { WaitForSingleObject(m, -1); return 0; }
static volatile int word;
static DWORD waker(void *) { SleepEx(20, 0); word = 1; WakeByAddressAll((void *)&word); return 0; }
static U64 apc;
static void on_apc(U64 v) { apc += v; }
static DWORD alertable(void *) { return SleepEx(5000, 1); }
static int inits;
static int init(void *, void *, void **) { SleepEx(5, 0); inits++; return 1; }
static DWORD initer(void *) { InitOnceExecuteOnce(&once, init, 0, 0); return inits; }
static volatile long fls_freed;
static void fls_free(void *p) { fls_freed += (long)(U64)p; }
static DWORD fls_index;
static DWORD fls_thread(void *) { FlsSetValue(fls_index, (void *)3); return 0; }

static void *main_fiber, *other;
static int steps;
static void fiber(void *p) {
    double d = 1.5;
    for (;;) {
        try { if (steps == 2) throw 5; } catch (int v) { steps += v; }
        steps++; d *= 2;
        if (d < 0) return;
        SwitchToFiber(main_fiber);
    }
}
static DWORD stackeater(void *) { volatile char big[600000]; for (int i = 0; i < 600000; i += 1000) big[i] = 1; return big[599000]; }

extern "C" void start() {
    InitializeCriticalSection(cs);
    run(locker, 8, false, true);
    check(counter == 800000, "SRW lock excludes 8 threads");
    counter = 0;
    run(locker, 8, false, false);
    check(counter == 800000, "critical section excludes 8 threads and nests");
    run(mixed, 8, true, false);
    check(shared_ok && pair[0] == 200000, "readers never see a half-done write");
    HANDLE c[4] = {CreateThread(0, 0, consumer, 0, 0, 0), CreateThread(0, 0, consumer, 0, 0, 0), CreateThread(0, 0, consumer, 0, 0, 0), CreateThread(0, 0, producer, 0, 0, 0)};
    check(WaitForMultipleObjects(4, c, 1, 20000) == 0 && consumed == 100000, "condition variable loses no wake-up");

    DWORD code = 0;
    HANDLE t = CreateThread(0, 0, tls_thread, 0, 0, 0);
    WaitForSingleObject(t, -1); GetExitCodeThread(t, &code);
    check(code == 59 && tls == 5, "thread_local starts fresh in every thread");
    t = CreateThread(0, 0, exits, 0, 0, 0);
    WaitForSingleObject(t, -1); GetExitCodeThread(t, &code);
    check(code == 1234, "ExitThread from a nested call");
    t = CreateThread(0, 0, tls_thread, 0, 4, 0);
    check(WaitForSingleObject(t, 30) == 0x102 && ResumeThread(t) == 1 && WaitForSingleObject(t, 5000) == 0, "suspended start");

    ping = CreateEventW(0, 0, 0, 0); pong = CreateEventW(0, 0, 0, 0);
    t = CreateThread(0, 0, ponger, 0, 0, 0);
    bool good = true;
    for (int i = 0; i < 20000; i++) { SetEvent(ping); good &= WaitForSingleObject(pong, 5000) == 0; }
    check(good, "20000 event round trips");
    HANDLE s = CreateSemaphoreW(0, 2, 3, 0);
    check(!WaitForSingleObject(s, 0) && !WaitForSingleObject(s, 0) && WaitForSingleObject(s, 0) == 0x102 && !ReleaseSemaphore(s, 4, 0) && ReleaseSemaphore(s, 3, 0), "semaphore limits");
    HANDLE m = CreateMutexW(0, 0, 0);
    t = CreateThread(0, 0, abandons, m, 0, 0);
    WaitForSingleObject(t, -1);
    check(WaitForSingleObject(m, 1000) == 0x80 && ReleaseMutex(m) && !ReleaseMutex(m), "abandoned mutex");
    HANDLE both[2] = {m, CreateEventW(0, 1, 0, 0)};
    check(WaitForMultipleObjects(2, both, 1, 30) == 0x102 && !ReleaseMutex(m), "waiting for all takes nothing on timeout");
    HANDLE n1 = CreateEventW(0, 1, 1, L"name"), n2 = CreateEventW(0, 1, 0, L"name");
    check(GetLastError() == 183 && WaitForSingleObject(n2, 0) == 0, "named events are shared");

    CreateThread(0, 0, waker, 0, 0, 0);
    int zero = 0;
    while (word == 0) WaitOnAddress(&word, &zero, 4, 5000);
    check(word == 1, "WaitOnAddress");
    t = CreateThread(0, 0, alertable, 0, 0, 0);
    SleepEx(20, 0); QueueUserAPC(on_apc, t, 7);
    WaitForSingleObject(t, -1); GetExitCodeThread(t, &code);
    check(code == 0xc0 && apc == 7, "APC interrupts an alertable sleep");
    HANDLE o[4];
    for (auto &h : o) h = CreateThread(0, 0, initer, 0, 0, 0);
    WaitForMultipleObjects(4, o, 1, -1);
    check(inits == 1, "InitOnce runs once");
    fls_index = FlsAlloc(fls_free);
    t = CreateThread(0, 0, fls_thread, 0, 0, 0);
    WaitForSingleObject(t, -1);
    check(fls_freed == 3, "FLS callback runs at thread exit");

    main_fiber = ConvertThreadToFiber(0);
    other = CreateFiber(0, fiber, 0);
    for (int i = 0; i < 4; i++) SwitchToFiber(other);
    check(steps == 9, "fibers switch and handle exceptions on their own stacks");
    DeleteFiber(other);
    t = CreateThread(0, 1 << 20, stackeater, 0, 0, 0);
    WaitForSingleObject(t, -1); GetExitCodeThread(t, &code);
    check(code == 1, "large stack frames");
    ExitProcess(failures);
}
