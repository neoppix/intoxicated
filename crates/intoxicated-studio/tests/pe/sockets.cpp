#include "win.h"
#define NET extern "C" __declspec(dllimport)
typedef U64 SOCKET;
struct Buf { unsigned len; char *p; };
struct Ov { U64 internal, high, offset; HANDLE event; };
struct In4 { unsigned short family, port; unsigned addr; char zero[8]; };
struct Set { unsigned n; SOCKET s[64]; };
struct Net { int events, errors[10]; };
NET int __stdcall WSAStartup(unsigned short, void *);
NET int __stdcall WSAGetLastError();
NET SOCKET __stdcall WSASocketW(int, int, int, void *, unsigned, DWORD);
NET int __stdcall closesocket(SOCKET);
NET int __stdcall bind(SOCKET, const void *, int);
NET int __stdcall listen(SOCKET, int);
NET SOCKET __stdcall accept(SOCKET, void *, int *);
NET int __stdcall connect(SOCKET, const void *, int);
NET int __stdcall getsockname(SOCKET, void *, int *);
NET int __stdcall send(SOCKET, const char *, int, int);
NET int __stdcall recv(SOCKET, char *, int, int);
NET int __stdcall select(int, Set *, Set *, Set *, const int *);
NET int __stdcall ioctlsocket(SOCKET, int, unsigned *);
NET int __stdcall setsockopt(SOCKET, int, int, const char *, int);
NET int __stdcall WSASend(SOCKET, Buf *, DWORD, DWORD *, DWORD, Ov *, void *);
NET int __stdcall WSARecv(SOCKET, Buf *, DWORD, DWORD *, DWORD *, Ov *, void *);
NET int __stdcall WSAIoctl(SOCKET, DWORD, void *, DWORD, void *, DWORD, DWORD *, void *, void *);
NET int __stdcall WSAEventSelect(SOCKET, HANDLE, long);
NET int __stdcall WSAEnumNetworkEvents(SOCKET, HANDLE, Net *);
NET int __stdcall WSAGetOverlappedResult(SOCKET, Ov *, DWORD *, int, DWORD *);
NET int __stdcall getaddrinfo(const char *, const char *, const void *, void **);
NET void __stdcall freeaddrinfo(void *);
NET int __stdcall getsockopt(SOCKET, int, int, char *, int *);

typedef int (*ConnectEx)(SOCKET, const void *, int, void *, DWORD, DWORD *, Ov *);
typedef int (*AcceptEx)(SOCKET, SOCKET, void *, DWORD, DWORD, DWORD, DWORD *, Ov *);
static SOCKET tcp() { return WSASocketW(2, 1, 6, 0, 0, 1); }
static In4 local(SOCKET s) { In4 a = {2, 0, 0x0100007f}; bind(s, &a, 16); int n = 16; getsockname(s, &a, &n); return a; }
static char big[1 << 20], got[1 << 20];
static DWORD late(void *p) { SleepEx(50, 0); send((SOCKET)p, "late", 4, 0); return 0; }
static DWORD closer(void *p) { SleepEx(100, 0); closesocket((SOCKET)p); return 0; }

extern "C" void start() {
    char wsa[512];
    check(WSAStartup(0x202, wsa) == 0, "WSAStartup");
    SOCKET l = tcp();
    In4 at = local(l);
    check(at.port != 0 && at.family == 2 && listen(l, 5) == 0, "bind, getsockname and listen");

    HANDLE port = CreateIoCompletionPort((HANDLE)-1, 0, 0, 0);
    CreateIoCompletionPort((HANDLE)l, port, 1, 0);
    U64 ga[2] = {0x11cfcbacb5367df1ull, 0x92e5005fa1489c95ull}, gc[2];
    unsigned char ag[16] = {0xf1,0x7d,0x36,0xb5,0xac,0xcb,0xcf,0x11,0x95,0xca,0x00,0x80,0x5f,0x48,0xa1,0x92};
    unsigned char cg[16] = {0xb9,0x07,0xa2,0x25,0xf3,0xdd,0x60,0x46,0x8e,0xe9,0x76,0xe5,0x8c,0x74,0x06,0x3e};
    AcceptEx acceptex = 0; ConnectEx connectex = 0; DWORD n = 0, fl = 0;
    WSAIoctl(l, 0xc8000006, ag, 16, &acceptex, 8, &n, 0, 0);
    WSAIoctl(l, 0xc8000006, cg, 16, &connectex, 8, &n, 0, 0);
    check(acceptex && connectex, "extension functions");
    if (!acceptex || !connectex) ExitProcess(99);

    SOCKET srv = tcp(), cli = tcp();
    char ab[64]; Ov oa = {}, oc = {}, ov = {}, ow = {}, *done; U64 key;
    bool ok = !acceptex(l, srv, ab, 0, 32, 32, &n, &oa) && WSAGetLastError() == 997;
    check(ok && !GetQueuedCompletionStatus(port, &n, &key, &done, 30) && !done, "AcceptEx waits");
    local(cli);
    CreateIoCompletionPort((HANDLE)cli, port, 2, 0);
    ok = connectex(cli, &at, 16, 0, 0, &n, &oc) || WSAGetLastError() == 997;
    int seen = 0;
    for (int i = 0; i < 2; i++)
        if (GetQueuedCompletionStatus(port, &n, &key, &done, 2000)) seen |= done == &oa && key == 1 ? 1 : done == &oc && key == 2 ? 2 : 0;
    check(ok && seen == 3, "AcceptEx and ConnectEx complete through the port");
    setsockopt(srv, 0xffff, 0x700b, (char *)&l, 8);
    CreateIoCompletionPort((HANDLE)srv, port, 3, 0);

    char rb[16]; Buf b = {16, rb};
    fl = 0;
    ok = WSARecv(srv, &b, 1, &n, &fl, &ov, 0) == -1 && WSAGetLastError() == 997;
    Buf w = {5, (char *)"hello"};
    ok = ok && (WSASend(cli, &w, 1, &n, 0, &ow, 0) == 0 || WSAGetLastError() == 997);
    seen = 0;
    for (int i = 0; i < 2; i++)
        if (GetQueuedCompletionStatus(port, &n, &key, &done, 2000) && n == 5) seen |= done == &ov ? 1 : done == &ow ? 2 : 0;
    check(ok && seen == 3 && rb[0] == 'h' && rb[4] == 'o', "overlapped send and receive");

    for (int i = 0; i < sizeof big; i++) big[i] = i * 7 + (i >> 9);
    w = {sizeof big, big}; ow = {};
    WSASend(cli, &w, 1, 0, 0, &ow, 0);
    int total = 0;
    while (total < sizeof got) { int r = recv(srv, got + total, sizeof got - total, 0); if (r <= 0) break; total += r; }
    bool same = total == sizeof got;
    for (int i = 0; i < total; i++) if (got[i] != big[i]) same = false;
    ok = GetQueuedCompletionStatus(port, &n, &key, &done, 2000) && done == &ow && n == sizeof big;
    check(ok && same, "a megabyte arrives intact and completes once");

    CreateThread(0, 0, late, (void *)cli, 0, 0);
    check(recv(srv, rb, 16, 0) == 4, "a blocking receive waits");

    Set r = {1, {srv}}; int tv[2] = {0, 20000};
    check(select(0, &r, 0, 0, tv) == 0 && r.n == 0, "select times out");
    send(cli, "x", 1, 0); r = {2, {l, srv}}; tv[0] = 2;
    check(select(0, &r, 0, 0, tv) == 1 && r.n == 1 && r.s[0] == srv, "select finds the readable socket");
    recv(srv, rb, 16, 0);
    unsigned one = 1; ioctlsocket(srv, 0x8004667e, &one);
    check(recv(srv, rb, 16, 0) == -1 && WSAGetLastError() == 10035, "a non-blocking receive would block");

    HANDLE ev = CreateEventW(0, 1, 0, 0); Net ne;
    WSAEventSelect(srv, ev, 1 | 2 | 32);
    ok = WaitForSingleObject(ev, 2000) == 0; WSAEnumNetworkEvents(srv, ev, &ne);
    check(ok && ne.events == 2, "event select: writable");
    send(cli, "y", 1, 0);
    ok = WaitForSingleObject(ev, 2000) == 0; WSAEnumNetworkEvents(srv, ev, &ne);
    check(ok && ne.events == 1 && WaitForSingleObject(ev, 50) == 0x102, "event select: readable, once");
    recv(srv, rb, 16, 0);
    send(cli, "z", 1, 0);
    ok = WaitForSingleObject(ev, 2000) == 0; WSAEnumNetworkEvents(srv, ev, &ne);
    check(ok && ne.events == 1, "event select: again after a receive");
    recv(srv, rb, 16, 0);

    ov = {}; b = {16, rb}; fl = 0;
    WSARecv(cli, &b, 1, &n, &fl, &ov, 0);
    HANDLE c = CreateThread(0, 0, closer, (void *)cli, 0, 0);
    ok = !GetQueuedCompletionStatus(port, &n, &key, &done, 2000) && done == &ov;
    check(ok && GetLastError() == 995, "closing a socket aborts its receive");
    ok = WaitForSingleObject(ev, 2000) == 0; WSAEnumNetworkEvents(srv, ev, &ne);
    check(ok && ne.events == 32, "event select: closed by the other side");

    SOCKET bad = tcp(); In4 nobody = local(bad); closesocket(bad);
    SOCKET s2 = tcp();
    check(connect(s2, &nobody, 16) == -1 && WSAGetLastError() == 10061, "connection refused");

    SOCKET s3 = tcp(); Ov or_ = {}; local(s3); CreateIoCompletionPort((HANDLE)s3, port, 9, 0);
    ok = connectex(s3, &nobody, 16, 0, 0, &n, &or_);
    if (!ok && WSAGetLastError() == 997) { ok = !GetQueuedCompletionStatus(port, &n, &key, &done, 2000) && done == &or_ && GetLastError() == 1225; }
    else ok = WSAGetLastError() == 10061;
    check(ok, "overlapped connection refused");

    // The same without blocking: only the exception set hears of it, and the
    // reason is still there afterwards.
    SOCKET s4 = tcp(); unsigned on = 1; ioctlsocket(s4, 0x8004667e, &on);
    connect(s4, &nobody, 16);
    Set ws = {1, {s4}}, es = {1, {s4}}; int two[2] = {2, 0}, why = 0, whyn = 4;
    ok = select(0, 0, &ws, &es, two) == 1 && ws.n == 0 && es.n == 1;
    check(ok, "select: connection refused");
    getsockopt(s4, 0xffff, 0x1007, (char *)&why, &whyn);
    check(why == 10061, "the reason of a refused connection");

    SOCKET s5 = tcp(); HANDLE ev5 = CreateEventW(0, 1, 0, 0);
    WSAEventSelect(s5, ev5, 0x3b);
    connect(s5, &nobody, 16);
    ok = WaitForSingleObject(ev5, 2000) == 0; WSAEnumNetworkEvents(s5, ev5, &ne);
    check(ok && ne.events & 16 && ne.errors[4] == 10061, "event select: connection refused");
    ws = {1, {s5}}; es = {1, {s5}};
    check(select(0, 0, &ws, &es, two) == 1 && es.n == 1, "select after the event of a refused connection");
    why = 0; getsockopt(s5, 0xffff, 0x1007, (char *)&why, &whyn);
    check(why == 10061, "the reason after the event");

    // FreeBSD answers 200 of these a second, hence the pause.
    // The refusal races with everything else, so once is not enough. The order
    // of calls is that of libcurl.
    int silent = 0, causeless = 0, unseen = 0;
    for (int i = 0; i < 1000; i++) {
        SleepEx(8, 0);
        SOCKET s6 = tcp(); ioctlsocket(s6, 0x8004667e, &on);
        WSAEventSelect(s6, ev5, 0x3b);
        connect(s6, &nobody, 16);
        send(s6, "", 0, 0);
        WSAEventSelect(s6, ev5, 0x3b);
        if (WaitForSingleObject(ev5, 1000) != 0) silent++;
        WSAEnumNetworkEvents(s6, ev5, &ne);
        why = 0; getsockopt(s6, 0xffff, 0x1007, (char *)&why, &whyn);
        ws = {1, {s6}}; es = {1, {s6}};
        if (why != 10061) causeless++;
        if (select(0, 0, &ws, &es, two) != 1 || es.n != 1) unseen++;
        closesocket(s6);
    }
    check(silent == 0, "1000 refused connections: every one sets the event");
    check(causeless == 0, "1000 refused connections: every one has its reason");
    check(unseen == 0, "1000 refused connections: select sees every one");

    // Nothing below may keep the socket thread busy: a refused connection,
    // data nobody reads, and an end that stays.
    SOCKET s7 = tcp(); ioctlsocket(s7, 0x8004667e, &on); HANDLE ev7 = CreateEventW(0, 1, 0, 0);
    WSAEventSelect(s7, ev7, 0x3b); connect(s7, &nobody, 16);
    ok = WaitForSingleObject(ev7, 1000) == 0;
    SOCKET l8 = tcp(); In4 at8 = local(l8); listen(l8, 5);
    SOCKET a8 = tcp(); connect(a8, &at8, 16); SOCKET b8 = accept(l8, 0, 0);
    HANDLE ev8 = CreateEventW(0, 1, 0, 0); WSAEventSelect(b8, ev8, 0x21);
    send(a8, "abcd", 4, 0);
    ok = ok && WaitForSingleObject(ev8, 1000) == 0;
    U64 made, gone, k0, u0, k1, u1;
    GetProcessTimes((HANDLE)-1, &made, &gone, &k0, &u0); SleepEx(300, 0);
    GetProcessTimes((HANDLE)-1, &made, &gone, &k1, &u1);
    check(ok && k1 + u1 - k0 - u0 < 500000, "refused and unread sockets cost nothing while idle");
    WSAEnumNetworkEvents(b8, ev8, &ne); ok = ne.events == 1;
    ok = ok && recv(b8, rb, 2, 0) == 2 && WaitForSingleObject(ev8, 1000) == 0;
    WSAEnumNetworkEvents(b8, ev8, &ne); ok = ok && ne.events == 1;
    check(ok, "FD_READ comes once, and again for what is left");
    closesocket(a8); recv(b8, rb, 16, 0);
    ok = WaitForSingleObject(ev8, 1000) == 0; WSAEnumNetworkEvents(b8, ev8, &ne);
    ok = ok && ne.events == 0x20 && recv(b8, rb, 16, 0) == 0 && WaitForSingleObject(ev8, 50) == 258;
    GetProcessTimes((HANDLE)-1, &made, &gone, &k0, &u0); SleepEx(300, 0);
    GetProcessTimes((HANDLE)-1, &made, &gone, &k1, &u1);
    check(ok && k1 + u1 - k0 - u0 < 500000, "FD_CLOSE comes once and costs nothing after");

    SOCKET l9 = tcp(); In4 at9 = local(l9); listen(l9, 5);
    SOCKET a9 = tcp(); connect(a9, &at9, 16); SOCKET b9 = accept(l9, 0, 0);
    closesocket(b9); closesocket(l9);
    SOCKET c9 = tcp(), d9 = tcp();
    ok = bind(c9, &at9, 16) == 0 && listen(c9, 5) == 0;
    check(ok, "a port is free again while an old connection lingers");
    check(bind(d9, &at9, 16) == -1 && WSAGetLastError() == 10048, "a port somebody listens on is not");

    void *ai = 0;
    ok = getaddrinfo("127.0.0.1", "80", 0, &ai) == 0 && ai;
    In4 *res = ok ? *(In4 **)((char *)ai + 32) : 0;
    check(res && res->family == 2 && res->addr == 0x0100007f && res->port == 0x5000, "getaddrinfo");
    freeaddrinfo(ai);
    ExitProcess(failures);
}
