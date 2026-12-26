// The few Windows declarations the test programs need. No SDK is involved.
#pragma once
typedef unsigned long DWORD;
typedef unsigned long long U64;
typedef void *HANDLE;
#define IMP extern "C" __declspec(dllimport)
IMP void __stdcall ExitProcess(unsigned);
IMP HANDLE __stdcall GetStdHandle(DWORD);
IMP int __stdcall WriteFile(HANDLE, const void *, DWORD, DWORD *, void *);
IMP HANDLE __stdcall CreateThread(void *, U64, DWORD (*)(void *), void *, DWORD, DWORD *);
IMP void __stdcall ExitThread(DWORD);
IMP int __stdcall GetExitCodeThread(HANDLE, DWORD *);
IMP DWORD __stdcall ResumeThread(HANDLE);
IMP DWORD __stdcall WaitForSingleObject(HANDLE, DWORD);
IMP DWORD __stdcall WaitForMultipleObjects(DWORD, const HANDLE *, int, DWORD);
IMP DWORD __stdcall SleepEx(DWORD, int);
IMP int __stdcall GetProcessTimes(HANDLE, U64 *, U64 *, U64 *, U64 *);
IMP DWORD __stdcall QueueUserAPC(void (*)(U64), HANDLE, U64);
IMP HANDLE __stdcall CreateEventW(void *, int, int, const wchar_t *);
IMP int __stdcall SetEvent(HANDLE);
IMP HANDLE __stdcall CreateSemaphoreW(void *, int, int, const wchar_t *);
IMP int __stdcall ReleaseSemaphore(HANDLE, int, int *);
IMP HANDLE __stdcall CreateMutexW(void *, int, const wchar_t *);
IMP int __stdcall ReleaseMutex(HANDLE);
IMP int __stdcall CloseHandle(HANDLE);
IMP DWORD __stdcall GetLastError();
IMP void __stdcall AcquireSRWLockExclusive(void *);
IMP void __stdcall ReleaseSRWLockExclusive(void *);
IMP void __stdcall AcquireSRWLockShared(void *);
IMP void __stdcall ReleaseSRWLockShared(void *);
IMP void __stdcall InitializeCriticalSection(void *);
IMP void __stdcall EnterCriticalSection(void *);
IMP void __stdcall LeaveCriticalSection(void *);
IMP int __stdcall SleepConditionVariableSRW(void *, void *, DWORD, DWORD);
IMP int __stdcall SleepConditionVariableCS(void *, void *, DWORD);
IMP void __stdcall WakeAllConditionVariable(void *);
IMP void __stdcall WakeConditionVariable(void *);
IMP int __stdcall WaitOnAddress(volatile void *, void *, U64, DWORD);
IMP void __stdcall WakeByAddressAll(void *);
IMP int __stdcall InitOnceExecuteOnce(void *, int (*)(void *, void *, void **), void *, void **);
IMP HANDLE __stdcall CreateIoCompletionPort(HANDLE, HANDLE, U64, DWORD);
IMP int __stdcall GetQueuedCompletionStatus(HANDLE, DWORD *, U64 *, void *, DWORD);
IMP void *__stdcall ConvertThreadToFiber(void *);
IMP void *__stdcall CreateFiber(U64, void (*)(void *), void *);
IMP void __stdcall SwitchToFiber(void *);
IMP void __stdcall DeleteFiber(void *);
IMP void __stdcall RaiseException(DWORD, DWORD, DWORD, const U64 *);
IMP void *__stdcall AddVectoredExceptionHandler(DWORD, long (*)(void *));
IMP DWORD __stdcall RemoveVectoredExceptionHandler(void *);
IMP void *__stdcall VirtualAlloc(void *, U64, DWORD, DWORD);
IMP int __stdcall VirtualFree(void *, U64, DWORD);
IMP int __stdcall VirtualProtect(void *, U64, DWORD, DWORD *);
IMP DWORD __stdcall FlsAlloc(void (*)(void *));
IMP int __stdcall FlsSetValue(DWORD, void *);
IMP unsigned short __stdcall RtlCaptureStackBackTrace(DWORD, DWORD, void **, DWORD *);

void operator delete(void *, U64) noexcept {}
void operator delete(void *) noexcept {}
static int failures;
static void say(const char *s) {
    DWORD n = 0;
    while (s[n]) n++;
    WriteFile(GetStdHandle((DWORD)-11), s, n, &n, 0);
}
static void check(bool ok, const char *what) {
    say(ok ? "ok   " : "FAIL ");
    say(what);
    say("\n");
    if (!ok) failures++;
}
