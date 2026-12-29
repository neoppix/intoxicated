#!/usr/bin/env python3
# Logs crashes put into Studio, and places logging into a .md file.
# Author Mason Nunez, 2026, GPL V3 license.


  # intoxicated-report                 run Studio, write the report when it ends
  # intoxicated-report --log FILE      report from a log you already have
  # intoxicated-report -o bug.md       choose the output file
  
import argparse, collections, hashlib, ipaddress, os, re, shutil, subprocess, sys, tempfile, threading
import urllib.parse

ISSUES = "https://github.com/neoppix/intoxicated/issues"
TRACE = ["missing", "probes", "exceptions"]
PREFIX = re.compile(r"^\[\s*\d+\.\d{3} t\S+ ([\w:-]+)\] (.*)$")

# Names of values that sign someone in, as headers, "name=value" or JSON keys.
KEY = (r"(\.ROBLOSECURITY|authorization|x-csrf-token|cookie|password|client_?secret"
       r"|(?:access|refresh|id|session)[_-]?token|authentication-?ticket)")
# What stands between a name and its value. JSON inside a string has \" quotes.
SEP = r"""(\\*["']?\s*[:=])"""

SECRETS = [
    (re.compile(r"roblox-studio(-auth)?:\S+"), "roblox-studio-link:<removed>"),
    (re.compile(r"_\|WARNING:[^\s\"']+"), "<cookie removed>"),
    # A quoted value goes up to its closing quote, so the rest of the JSON stays.
    (re.compile(KEY + SEP + r"""(\s*)(\\*["'])(.*?)(?<!\\)\4""", re.I), r"\1\2\3\4<removed>\4"),
    # An unquoted or cut off value takes the rest of the line.
    (re.compile(KEY + SEP + r"""(?!\s*\\*["']?<removed>)[^\r\n]+""", re.I), r"\1\2<removed>"),
    (re.compile(r"\bBearer\s+[\w.~+/=-]+"), "Bearer <removed>"),
    (re.compile(r"\beyJ[\w-]+\.[\w-]+\.[\w-]+"), "<token removed>"),
    (re.compile(r"(https?://[^\s?#\"']+)[?#][^\s\"']+"), r"\1?<removed>"),
    (re.compile(r"\b[\w.+-]+@[\w-]+\.[\w.-]+\b"), "<email>"),
]

# Anything shaped like an IPv6 address; ipaddress decides whether it is one.
IPV6 = re.compile(r"(?<![\w.])[0-9a-fA-F]{0,4}(?::[0-9a-fA-F]{0,4}){2,7}(?:(?:\.\d{1,3}){3})?(?:%\w+)?(?!\w)")
IPV4 = re.compile(r"\b(?!127\.|0\.0\.)(?:(?:25[0-5]|2[0-4]\d|1?\d?\d)\.){3}(?:25[0-5]|2[0-4]\d|1?\d?\d)\b")
# FreeBSD and Windows spellings of a home folder.
HOME = re.compile(r"((?:/usr/home|/home|\\home|[Uu]sers)[/\\]+)[^/\\\s\"':]+")


def hide_ipv6(match):
    text = match.group()
    # A colon that only ends a phrase, as in "2001:db8::1: refused".
    end = ":" if text.endswith(":") and not text.endswith("::") else ""
    address = text[:len(text) - len(end)]
    try:
        ip = ipaddress.ip_address(address.split("%")[0])
    except ValueError:
        return text
    if ip.is_loopback or ip.is_unspecified:
        return text
    return "<ip>" + end


def redact(text):
    home = os.path.expanduser("~")
    if len(home) > 1:
        text = text.replace(home, "~").replace(home.replace("/", "\\"), "~")
    for pattern, repl in SECRETS:
        text = pattern.sub(repl, text)
    text = IPV6.sub(hide_ipv6, text)
    text = IPV4.sub("<ip>", text)
    text = HOME.sub(r"\1<user>", text)
    user = os.environ.get("USER", "")
    if len(user) > 2 and user != "root":
        text = re.sub(rf"(?<![\w]){re.escape(user)}(?![\w])", "<user>", text)
    return text

# Took half of my day to fix this, Fuck my life. 

def parse(lines):
    r = {"title": None, "registers": [], "stack": [], "missing": [],
         "warnings": [], "probes": [], "exceptions": collections.deque(maxlen=15),
         "tail": collections.deque(maxlen=30)}
    part = None
    for line in lines:
        line = line.rstrip("\r\n")
        if line:
            r["tail"].append(line)
        m = PREFIX.match(line)
        if m:
            part = None
            cat, msg = m.groups()
            if cat in ("warnings", "warning") and msg not in r["warnings"]:
                r["warnings"].append(msg)
            elif cat == "probes" and msg not in r["probes"]:
                r["probes"].append(msg)
            elif cat == "exceptions":
                r["exceptions"].append(msg)
        elif line.startswith("==== Studio stopped: "):
            r["title"] = line.split(": ", 1)[1]
            r["registers"], r["stack"], r["missing"] = [], [], []
            part = "registers"
        elif part and line.strip() == "stack:":
            part = "stack"
        elif part and re.search(r"different imports still missing$", line):
            part = "missing"
        elif part and line.strip():
            r[part].append(line.strip() if part == "missing" else line)
    return r


def signature(r):
    """The same fault gives the same id, whatever the addresses were."""
    frames = [re.sub(r"0x[0-9a-fA-F]+", "", f.split(None, 1)[-1]) for f in r["stack"][:4]]
    text = re.sub(r"0x[0-9a-fA-F]+|\d+", "#", r["title"] or "") + "".join(frames)
    return "ixs-" + hashlib.sha256(text.encode()).hexdigest()[:10]


def ask(*cmd):
    try:
        out = subprocess.run(cmd, capture_output=True, text=True, timeout=10)
        return out.stdout.strip() if out.returncode == 0 else ""
    except (OSError, subprocess.TimeoutExpired):
        return ""


def system_info(repo):
    cache = os.environ.get("XDG_CACHE_HOME") or os.path.expanduser("~/.cache")
    try:
        with open(os.path.join(cache, "intoxicated/studio/current")) as f:
            studio = f.read().strip()
    except OSError:
        studio = ""
    gpus = [b for b in re.split(r"\n(?=\S)", ask("pciconf", "-lv")) if b.startswith("vgapci")]
    gpu = "; ".join(" ".join(re.findall(r"(?:vendor|device)\s*=\s*'(.*)'", b)) for b in gpus)
    info = {
        "System": ask("freebsd-version", "-ku").replace("\n", " / ") or ask("uname", "-sr"),
        "GPU": gpu,
        "GPU driver": ask("pkg", "query", "%n-%v", "nvidia-driver") or ask("pkg", "query", "%n-%v", "drm-kmod"),
        "Window manager": os.environ.get("XDG_CURRENT_DESKTOP", ""),
        "Session": os.environ.get("XDG_SESSION_TYPE", ""),
        "Intoxicated commit": ask("git", "-C", repo, "log", "-1", "--format=%h %s"),
        "Studio": studio,
    }
    return {k: v or "unknown" for k, v in info.items()}


def block(title, lines, limit=60):
    lines = list(lines)
    if not lines:
        return ""
    more = f"\n... and {len(lines) - limit} more" if len(lines) > limit else ""
    body = "\n".join(lines[:limit]).replace("```", "'''")
    return f"\n### {title}\n\n```\n{body}{more}\n```\n"


def report(r, info, status, stderr):
    title = r["title"] or "Studio ended without a crash report"
    out = f"# {title}\n\n"
    if r["title"]:
        out += f"Signature: `{signature(r)}`\n\n"
    if status is not None:
        out += f"Exit status: {status}\n\n"
    out += "**What I was doing:** (fill this in)\n\n"
    out += "".join(f"- {k}: {v}\n" for k, v in info.items())
    out += block("Stack", r["stack"], 48) + block("Registers", r["registers"])
    out += block("Warnings", r["warnings"]) + block("Lookups that found nothing", r["probes"])
    out += block("Last exceptions", r["exceptions"]) + block("Missing imports", r["missing"])
    out += block("Error output", stderr)
    if not r["title"]:
        out += block("End of log", r["tail"])
    return redact(out)


def run_studio(command, log):
    traces = os.environ.get("INTOXICATED_STUDIO_TRACE", "").split(",")
    env = dict(os.environ, INTOXICATED_STUDIO_LOG=log,
               INTOXICATED_STUDIO_TRACE=",".join(dict.fromkeys(t for t in traces + TRACE if t)))
    proc = subprocess.Popen(command, env=env, stderr=subprocess.PIPE)
    tail = collections.deque(maxlen=40)

    def tee():
        for raw in proc.stderr:
            sys.stderr.buffer.write(raw)
            sys.stderr.flush()
            tail.append(raw.decode(errors="replace").rstrip())

    reader = threading.Thread(target=tee, daemon=True)
    reader.start()
    while True:
        try:
            status = proc.wait()
            break
        except KeyboardInterrupt:  # hang: stop Studio, but still writes the report into home
            proc.terminate()
    reader.join(2)  # a browser that Studio opened may keep the pipe open
    return status, list(tail)


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--log", help="read this log instead of starting Studio")
    p.add_argument("-o", "--output", default="studio-report.md")
    p.add_argument("--studio", default="intoxicated-studio", help="launcher to run")
    p.add_argument("--repo", default=os.environ.get("INTOXICATED_REPO") or os.path.expanduser("~/intoxicated"))
    a = p.parse_args()

    status, stderr, temp = None, [], None
    log = a.log
    if not log:
        if not shutil.which(a.studio):
            sys.exit(f"intoxicated-report: {a.studio} was not found")
        temp = tempfile.TemporaryDirectory(prefix="intox-report-")
        log = os.path.join(temp.name, "studio.log")
        status, stderr = run_studio([a.studio], log)
    try:
        with open(log, errors="replace") as f:
            r = parse(f)
    except OSError as e:
        if a.log:
            sys.exit(f"intoxicated-report: {e}")
        r = parse([])
    finally:
        if temp:
            temp.cleanup()

    if status == 0 and not r["title"]:
        print("intoxicated-report: Studio closed normally, nothing to report")
        return
    with open(a.output, "w") as f:
        f.write(report(r, system_info(a.repo), status, stderr))
    print(f"Wrote {a.output}. Read it before posting.")
    if r["title"]:
        query = urllib.parse.quote(f'"{signature(r)}"')
        print(f"Already reported? {ISSUES}?q={query}")
    print(f"If not, paste it into {ISSUES}/new")


if __name__ == "__main__":
    main()
