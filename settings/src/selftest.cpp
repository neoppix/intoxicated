// `intoxicated-settings --self-test`: the app's own load and save code run
// against a scratch XDG_CONFIG_HOME and XDG_DATA_HOME (CTest runs it). It
// refuses to start unless every path it would write is inside the scratch
// directory, so the real settings.conf and profiles are never touched.

#include "core.h"

#include <QCoreApplication>
#include <QDebug>
#include <QDir>
#include <QElapsedTimer>
#include <QProcess>
#include <QThread>
#include <QFile>
#include <QFileInfo>
#include <QJsonDocument>
#include <QJsonObject>
#include <QRegularExpression>
#include <QTemporaryDir>

#include <fcntl.h>
#include <sys/file.h>
#include <unistd.h>

#include <cstdio>

namespace intox {

namespace {

int g_checks = 0;
int g_failures = 0;

void check(bool ok, const QString &what) {
    ++g_checks;
    if (!ok) {
        ++g_failures;
        std::fprintf(stderr, "FAIL: %s\n", qPrintable(what));
    }
}

template <typename T>
QString describe(const T &value) {
    QString text;
    QDebug(&text) << value;
    return text;
}

template <typename A, typename B>
void same(const A &got, const B &want, const QString &what) {
    const bool ok = got == want;
    if (!ok)
        std::fprintf(stderr, "  got:  %s\n  want: %s\n", qPrintable(describe(got)), qPrintable(describe(want)));
    check(ok, what);
}

QByteArray readAll(const QString &path) {
    QFile f(path);
    return f.open(QIODevice::ReadOnly) ? f.readAll() : QByteArray("<unreadable>");
}

void writeAll(const QString &path, const QByteArray &data) {
    QDir().mkpath(QFileInfo(path).absolutePath());
    QFile f(path);
    if (f.open(QIODevice::WriteOnly | QIODevice::Truncate))
        f.write(data);
}

// Entries of DIR other than the ones named, to catch a temporary file that
// was left behind instead of renamed.
QStringList strays(const QString &dir, const QStringList &expected) {
    QStringList out;
    for (const QString &name : QDir(dir).entryList(QDir::AllEntries | QDir::NoDotAndDotDot | QDir::Hidden)) {
        if (!expected.contains(name))
            out.append(name);
    }
    return out;
}

void testPaths(const QString &scratch) {
    same(settingsConfPath(), scratch + "/config/intoxicated/settings.conf", "settings.conf path");
    same(flagsPath("alt"), scratch + "/data/intoxicated/profiles/alt/flags.json", "flags.json path");
    const QByteArray saved = qgetenv("XDG_CONFIG_HOME");
    qputenv("XDG_CONFIG_HOME", "");
    same(configHome(), QDir::homePath() + "/.config", "an empty XDG_CONFIG_HOME falls back to ~/.config");
    qputenv("XDG_CONFIG_HOME", saved);
}

void testSettingsConf() {
    const QString path = settingsConfPath();
    const QByteArray original = "# Written by hand\n"
                                "\n"
                                "INTOXICATED_FULLSCREEN=1\n"
                                "INTOXICATED_SOMETHING_NEW=keep me\n"
                                "PATH=/not/ours\n"
                                "  INTOXICATED_INDENTED=1\n"
                                "INTOXICATED_MONITOR=0\n"
                                "export INTOXICATED_EXPORTED=1\n"
                                "INTOXICATED_MONITOR=1\n"
                                "# trailing comment\n";
    writeAll(path, original);
    QFile::setPermissions(path, QFileDevice::ReadOwner | QFileDevice::WriteOwner);

    SettingsConf conf;
    QString error;
    check(conf.load(path, &error), "settings.conf loads: " + error);
    same(conf.text().toUtf8(), original, "an unchanged settings.conf is written back as it was");
    same(conf.value("INTOXICATED_MONITOR").value_or("<none>"), QString("1"), "the last line for a key wins");
    same(conf.value("INTOXICATED_SOMETHING_NEW").value_or("<none>"), QString("keep me"), "unknown keys read");
    check(!conf.contains("INTOXICATED_INDENTED"), "an indented line is not a setting");
    check(!conf.contains("INTOXICATED_EXPORTED"), "an export line is not a setting");

    check(conf.set("INTOXICATED_MONITOR", "2"), "set an existing key");
    check(conf.set("INTOXICATED_RESOLUTION", "1920x1080"), "set a new key");
    check(conf.set("INTOXICATED_X", "$(touch pwned)"), "a value is literal text");
    conf.remove("INTOXICATED_FULLSCREEN");
    check(!conf.set("INTOXICATED_BAD", "two\nlines"), "a value with a line break is refused");
    check(!conf.set("INTOXICATED_BAD", "cr\r"), "a value with a carriage return is refused");
    check(!conf.set("PATH", "/x"), "a key that is not INTOXICATED_ is refused");
    check(!conf.set("INTOXICATED_", "x"), "INTOXICATED_ alone is refused");
    check(!conf.set("INTOXICATED_lower", "x"), "a lower-case key is refused");
    check(conf.save(&error), "settings.conf saves: " + error);

    same(readAll(path),
         QByteArray("# Written by hand\n"
                    "\n"
                    "INTOXICATED_SOMETHING_NEW=keep me\n"
                    "PATH=/not/ours\n"
                    "  INTOXICATED_INDENTED=1\n"
                    "export INTOXICATED_EXPORTED=1\n"
                    "INTOXICATED_MONITOR=2\n"
                    "# trailing comment\n"
                    "INTOXICATED_RESOLUTION=1920x1080\n"
                    "INTOXICATED_X=$(touch pwned)\n"),
         "settings.conf round trip keeps every line it does not manage");
    same(int(QFileInfo(path).permissions() & 0x7777),
         int(QFileDevice::ReadOwner | QFileDevice::WriteOwner | QFileDevice::ReadUser | QFileDevice::WriteUser),
         "the file keeps its permissions");
    same(strays(QFileInfo(path).absolutePath(), {"settings.conf"}), QStringList(), "no temporary file is left");

    check(editSetting("INTOXICATED_PRESENT_MODE", QString("mailbox"), &error), "editSetting sets: " + error);
    check(editSetting("INTOXICATED_MONITOR", std::nullopt, &error), "editSetting removes: " + error);
    SettingsConf back;
    back.load(path);
    same(back.value("INTOXICATED_PRESENT_MODE").value_or("<none>"), QString("mailbox"), "editSetting wrote");
    check(!back.contains("INTOXICATED_MONITOR"), "editSetting removed the key");
    check(back.text().startsWith("# Written by hand\n\nINTOXICATED_SOMETHING_NEW=keep me\n"), "comments survive");

    // A file with no final newline, and a missing file.
    writeAll(path, "INTOXICATED_A=1");
    conf.load(path);
    conf.set("INTOXICATED_B", "2");
    conf.save();
    same(readAll(path), QByteArray("INTOXICATED_A=1\nINTOXICATED_B=2\n"), "a last line without a newline");
    QFile::remove(path);
    check(conf.load(path, &error) && conf.text().isEmpty(), "a missing settings.conf is empty");
    conf.clear();
    check(conf.save(&error) && readAll(path).isEmpty(), "an emptied settings.conf is an empty file");
}

void testFlagRules() {
    for (const char *ok : {"FFlagDebugGraphicsPreferVulkan", "DFFlagX", "SFFlagX_1", "FIntA", "DFIntA", "FStringA",
                           "DFStringA", "FLogA", "DFLogA"})
        check(checkFlagName(ok).isEmpty(), QString("valid name %1").arg(ok));
    for (const char *bad : {"", "FFlag", "DFInt", "Foo", "fflagX", "FFlag-x", "FIntA b", "FStringA.b", "IntoxicatedX",
                            "XFFlagA"})
        check(!checkFlagName(bad).isEmpty(), QString("invalid name %1").arg(bad));

    struct V {
        const char *name, *value, *normalised;
    };
    const V good[] = {
        {"FFlagA", "true", "True"},     {"FFlagA", "FALSE", "False"},  {"DFFlagA", " True ", "True"},
        {"SFFlagA", "false", "False"},  {"FIntA", "42", "42"},         {"DFIntA", "-5", "-5"},
        {"FIntA", "0042", "42"},        {"FIntA", "+7", "7"},          {"FIntA", "2147483647", "2147483647"},
        {"FStringA", "any thing", "any thing"}, {"FLogA", "7", "7"},   {"DFLogA", "", ""},
    };
    for (const V &v : good) {
        QString n;
        const QString why = checkFlagValue(v.name, v.value, &n);
        check(why.isEmpty() && n == v.normalised, QString("%1 = %2 gives %3 (%4)").arg(v.name, v.value, v.normalised, why));
    }
    const V bad[] = {
        {"FFlagA", "yes", ""}, {"FFlagA", "1", ""}, {"FIntA", "1.5", ""}, {"FIntA", "abc", ""},
        {"DFIntA", "", ""},    {"FIntA", "2147483648", ""}, {"FIntA", "12 3", ""},
    };
    for (const V &v : bad) {
        QString n;
        check(!checkFlagValue(v.name, v.value, &n).isEmpty(), QString("%1 = %2 is refused").arg(v.name, v.value));
    }
}

void testFlagsFiles() {
    const QString path = flagsPath("default");
    FlagsFile missing = loadFlags(path);
    check(!missing.exists && missing.error.isEmpty() && missing.values.isEmpty(), "a missing flags.json is empty");

    writeAll(path, R"({"FFlagA": true, "DFIntB": 12, "FStringC": "x", "FIntBig": 2147483647, "FLogD": 1.5})");
    FlagsFile file = loadFlags(path);
    check(file.exists && file.error.isEmpty(), "flags.json loads: " + file.error);
    same(file.values.value("FFlagA"), QString("true"), "a boolean is read as its JSON text");
    same(file.values.value("DFIntB"), QString("12"), "a number is read as its JSON text");
    same(file.values.value("FIntBig"), QString("2147483647"), "a large integer keeps every digit");
    same(file.values.value("FLogD"), QString("1.5"), "a fraction");

    QString error;
    check(editFlags(path, [](FlagMap &f) { f.insert("FIntNew", "3"); }, &error), "editFlags: " + error);
    const QJsonObject written = QJsonDocument::fromJson(readAll(path)).object();
    same(written.size(), 6, "every flag kept");
    check(written.value("DFIntB").isString() && written.value("DFIntB").toString() == "12", "written as strings");
    check(written.value("FIntNew").toString() == "3", "the new flag is there");
    same(strays(QFileInfo(path).absolutePath(), {"flags.json"}), QStringList(), "no temporary file is left");

    // Files that are not a usable object are never written over.
    for (const QByteArray &broken : {QByteArray("[1, 2]"), QByteArray("{\"FFlagA\": "), QByteArray("\"text\""),
                                     QByteArray("{\"FFlagA\": null}"), QByteArray("{\"A\": {\"b\": 1}}")}) {
        writeAll(path, broken);
        FlagsFile f = loadFlags(path);
        check(!f.error.isEmpty(), "broken flags.json is reported: " + QString::fromUtf8(broken));
        check(!editFlags(path, [](FlagMap &m) { m.insert("FFlagX", "True"); }, &error), "a broken file is not edited");
        same(readAll(path), broken, "a broken file is left as it was");
    }
    writeAll(path, "[1, 2]");
    check(loadFlags(path).error.contains("not a JSON object"), "the reason names the problem");
    const QString backup = backupBrokenFlags(path, &error);
    check(QRegularExpression("/flags\\.json\\.bad-[0-9]{8}-[0-9]{6}$").match(backup).hasMatch(),
          "the backup is flags.json.bad-<time>: " + backup + error);
    same(readAll(backup), QByteArray("[1, 2]"), "the backup holds the old text");
    FlagsFile fresh = loadFlags(path);
    check(fresh.exists && fresh.error.isEmpty() && fresh.values.isEmpty(), "and flags.json starts empty");
    QFile::remove(backup);

    writeAll(path, "  \n");
    check(loadFlags(path).error.isEmpty(), "a blank flags.json is an empty one");
}

void testImport() {
    const FlagMap current{{"FFlagA", "True"}, {"DFIntB", "1"}, {"FStringC", "x"}};
    FlagMap incoming;
    QStringList skipped;
    QString error;
    check(parseFlags(R"({"FFlagA": "true", "DFIntB": 2, "FIntNew": "0042", "FFlagBad": "maybe",
                        "NotAFlag": "1", "Nested": {"a": 1}})",
                     &incoming, &error, &skipped),
          "an import document parses: " + error);
    same(skipped, QStringList{"Nested"}, "a nested value is skipped, not fatal");
    const QList<ImportItem> plan = planImport(current, incoming, skipped);
    QStringList names;
    for (const ImportItem &item : plan)
        names.append(item.name);
    same(names, QStringList({"DFIntB", "FFlagBad", "FIntNew", "NotAFlag", "Nested"}),
         "the plan leaves out flags that already have that value");
    for (const ImportItem &item : plan) {
        if (item.name == "DFIntB")
            check(item.current == QString("1") && item.value == "2" && item.problem.isEmpty(), "DFIntB changes");
        if (item.name == "FIntNew")
            check(!item.current && item.value == "42" && item.problem.isEmpty(), "FIntNew is added, normalised");
        if (item.name == "FFlagBad" || item.name == "NotAFlag" || item.name == "Nested")
            check(!item.problem.isEmpty(), item.name + " cannot be imported");
    }
    FlagMap merged = current;
    applyImport(merged, plan, {"DFIntB", "FFlagBad", "NotAFlag", "Nested"});
    same(merged, FlagMap({{"FFlagA", "True"}, {"DFIntB", "2"}, {"FStringC", "x"}}),
         "only the ticked, valid flags are merged");
    applyImport(merged, plan, {"DFIntB", "FIntNew"});
    same(merged.value("FIntNew"), QString("42"), "a second pick adds the rest");

    FlagMap none;
    check(!parseFlags("[]", &none, &error), "an import that is not an object is refused");
    check(!parseFlags("not json", &none, &error), "an import that is not JSON is refused");
}

void testPresets() {
    const FlagMap defaults{{"FFlagUserLaunchedWithBloxstrap", "True"},
                           {"FFlagRenderShadowResolutionScaling", "False"},
                           {"FFlagVulkanAllocatorPoolSmallOnly", "False"},
                           {"FIntVulkanAllocatorKeepEmptyPages", "32"},
                           {"FFlagVulkanAllocatorEmptyPageBudget", "False"}};
    const QList<SwitchPreset> presets = switchPresets();
    same(presets.size(), 3, "three switches");
    const SwitchPreset &shadows = presets[0];
    const SwitchPreset &pooling = presets[1];
    const SwitchPreset &msaa = presets[2];

    FlagMap flags;
    check(presetIsOn(shadows, flags, defaults), "a built-in switch is on by default");
    check(presetIsOn(pooling, flags, defaults), "pooling is on by default");
    check(!presetIsOn(msaa, flags, defaults), "MSAA is off by default");
    check(!presetIsOn(shadows, flags, {}), "without the defaults a switch reads off");

    applyPreset(shadows, false, flags, defaults);
    same(flags, FlagMap({{"FFlagRenderShadowResolutionScaling", "True"}}), "turning a built-in off writes the opposite");
    check(!presetIsOn(shadows, flags, defaults), "and reads off");
    applyPreset(shadows, true, flags, defaults);
    check(flags.isEmpty() && presetIsOn(shadows, flags, defaults), "turning it on again restores the built-in");

    applyPreset(pooling, false, flags, defaults);
    same(flags,
         FlagMap({{"FFlagVulkanAllocatorPoolSmallOnly", "True"},
                  {"FIntVulkanAllocatorKeepEmptyPages", "0"},
                  {"FFlagVulkanAllocatorEmptyPageBudget", "True"}}),
         "pooling off writes all three");
    flags.insert("FIntVulkanAllocatorKeepEmptyPages", "32");
    check(!presetIsOn(pooling, flags, defaults), "pooling is on only when all three hold");
    applyPreset(pooling, true, flags, defaults);
    check(flags.isEmpty(), "pooling on removes all three");

    applyPreset(msaa, true, flags, defaults);
    same(flags, FlagMap({{"FIntDebugForceMSAASamples", "4"}}), "MSAA on");
    applyPreset(msaa, false, flags, defaults);
    check(flags.isEmpty(), "MSAA off removes it");

    FlagMap explicitFlags;
    applyPreset(shadows, true, explicitFlags, {});
    same(explicitFlags.value("FFlagRenderShadowResolutionScaling"), QString("False"),
         "with no built-in value, on is written out");
    check(presetIsOn(shadows, FlagMap({{"FFlagRenderShadowResolutionScaling", "false"}}), {}),
          "True/False compare without case");

    SettingsConf conf;
    conf.load(settingsConfPath());
    conf.clear();
    same(effectiveFps({}, defaults, conf), QString("9999"), "the launcher's fps by default");
    conf.set(kFpsSetting, "off");
    same(effectiveFps({}, defaults, conf), QString("60"), "INTOXICATED_FPS=off is Roblox's 60");
    conf.set(kFpsSetting, "144");
    same(effectiveFps({}, defaults, conf), QString("144"), "INTOXICATED_FPS");
    same(effectiveFps({{kFpsFlag, "240"}}, defaults, conf), QString("240"), "flags.json wins");
    same(effectiveFps({{kFpsFlag, "30000"}}, defaults, conf), QString("30000"), "high custom FPS is preserved");
    same(effectiveFps({{kFrameRate, "uncapped"}, {kFpsFlag, "9999"}}, defaults, conf),
         QString("uncapped"), "application policy wins over the launcher seed");
    same(effectiveFps({{kFrameRate, "30000"}}, defaults, conf), QString("30000"), "custom application target");
    same(effectiveFps({{kFrameRate, "0"}}, defaults, conf), QString("144"), "invalid target falls back");
    same(effectiveVideoMemory({}, defaults, SettingsConf()), QString("1610612736"), "1.5 GB by default");
    conf.set(kVideoMemorySetting, "off");
    same(effectiveVideoMemory({}, defaults, conf), QString(), "off is Roblox's default");
}

void testQualityPresets() {
    const QList<QualityPreset> presets = qualityPresets();
    QStringList names;
    for (const QualityPreset &p : presets)
        names.append(p.name);
    same(names, QStringList({"Potato", "Lowest", "Low", "Default", "High", "Competitive"}), "the six presets, in order");
    check(!presets[0].warning.isEmpty(), "Potato carries a warning");
    for (int i = 1; i < presets.size(); ++i)
        check(presets[i].warning.isEmpty(), presets[i].name + " has no warning");

    FlagMap flags{{"FFlagSomethingElse", "True"}};
    same(matchingQualityPreset(flags), 3, "no graphics flags is Default");
    applyQualityPreset(presets[0], flags);
    same(matchingQualityPreset(flags), 0, "Potato applied reads as Potato");
    same(flags.value("FIntViewportFrameMaxSize"), QString("0"), "Potato turns viewport frames off");
    applyQualityPreset(presets[1], flags);
    same(matchingQualityPreset(flags), 1, "Lowest applied over Potato reads as Lowest");
    check(!flags.contains("FIntViewportFrameMaxSize"), "and drops Potato's own keys");
    same(flags.value("FFlagDebugSkyGray"), QString("True"), "Lowest greys the sky");
    same(flags.value("FFlagSomethingElse"), QString("True"), "an unrelated flag is kept");

    applyQualityPreset(presets[4], flags);
    same(matchingQualityPreset(flags), 4, "High applied over Lowest reads as High");
    check(!flags.contains("FFlagDebugSkyGray") && !flags.contains("FIntFRMMaxGrassDistance"),
          "keys Lowest set and High does not are removed");
    same(flags.value("DFIntDebugFRMQualityLevelOverride"), QString("21"), "High is quality 21");

    flags.insert("DFIntDebugFRMQualityLevelOverride", "20");
    same(matchingQualityPreset(flags), -1, "an edited level is a custom mix");
    flags.insert("DFIntDebugFRMQualityLevelOverride", "021");
    same(matchingQualityPreset(flags), 4, "021 and 21 are the same value to the client");

    applyQualityPreset(presets[3], flags);
    same(flags, FlagMap({{"FFlagSomethingElse", "True"}}), "Default removes every graphics flag and nothing else");

    for (const QualityPreset &p : presets)
        for (const auto &[k, v] : p.flags) {
            QString normalised;
            check(checkFlagName(k).isEmpty() && checkFlagValue(k, v, &normalised).isEmpty(),
                  p.name + " writes a valid " + k);
        }
}

void testProfileFiles() {
    const FlagMap flags{{"DFIntTaskSchedulerTargetFps", "30000"}, {"FFlagDebugSkyGray", "True"}};
    const QByteArray doc = profileDocument("alt", flags);
    check(!doc.contains("cookie") && !doc.contains("session"), "an export holds no sign-in");
    ProfileFile file;
    QString error;
    check(parseProfileDocument(doc, &file, &error), "an export reads back: " + error);
    same(file.name, QString("alt"), "the name comes back");
    same(file.flags, flags, "the flags come back");

    check(!parseProfileDocument("[1,2]", &file, &error), "a JSON array is refused");
    check(!parseProfileDocument("{\"flags\":{}}", &file, &error), "a file without the marker is refused");
    check(!parseProfileDocument("{\"intoxicated-profile\":1}", &file, &error), "a file without flags is refused");

    const QByteArray odd = "{\"intoxicated-profile\":1,\"name\":\"../evil\",\"flags\":"
                           "{\"FFlagGood\":true,\"FIntNumber\":12,\"NotAFlag\":\"x\",\"FFlagBad\":\"maybe\","
                           "\"FStringList\":[1]}}";
    check(parseProfileDocument(odd, &file, &error), "a file with odd entries still reads: " + error);
    same(file.name, QString("imported"), "an unusable name becomes imported");
    same(file.flags, FlagMap({{"FFlagGood", "True"}, {"FIntNumber", "12"}}), "only valid flags are kept");
    same(file.skipped.size(), 3, "three are reported as left out");

    check(importProfile("imp1", flags, &error), "import creates a profile: " + error);
    same(loadFlags(flagsPath("imp1")).values, flags, "with the flags in its flags.json");
    check(!importProfile("imp1", flags, &error), "importing over an existing profile is refused");
    same(freeProfileName("imp1"), QString("imp1-2"), "a taken name gets a suffix");
    same(freeProfileName("fresh"), QString("fresh"), "a free name is kept");
    QString err2;
    deleteProfile("imp1", &err2);
}

void testVideoMemoryDefault() {
    QString error;
    writeAll(settingsConfPath(), "# mine\nINTOXICATED_FULLSCREEN=1\n");
    writeAll(flagsPath("alt"), R"({"FIntRenderForceVideoMemorySize": "1610612736", "FFlagA": "True"})");
    check(useRobloxVideoMemory("alt", &error), "Roblox's default: " + error);
    const FlagsFile f = loadFlags(flagsPath("alt"));
    check(!f.values.contains(kVideoMemoryFlag) && f.values.value("FFlagA") == "True", "the key left flags.json");
    same(readAll(settingsConfPath()), QByteArray("# mine\nINTOXICATED_FULLSCREEN=1\nINTOXICATED_VIDEO_MEMORY=off\n"),
         "and the launcher is told not to add it back");
    QDir(profileDir("alt")).removeRecursively();
    QFile::remove(settingsConfPath());
}

void testProfiles() {
    QString error;
    // The flags tests above made `default`; start from no profiles at all.
    QDir(profilesRoot()).removeRecursively();
    QList<ProfileInfo> list = listProfiles();
    check(list.size() == 1 && list[0].name == "default" && !list[0].exists, "default is listed before it exists");

    check(createProfile("alt", &error), "create alt: " + error);
    const QString alt = profileDir("alt");
    check(QFileInfo(alt).isDir(), "alt is a directory");
    same(int(QFileInfo(alt).permissions() & 0x0077), 0, "and owner only");
    check(!createProfile("alt", &error), "a second alt is refused");
    const QString longest(32, QLatin1Char('x'));
    check(createProfile(longest, &error), "32 characters: " + error);
    for (const QString &bad : {QString(), QString("../x"), QString("a b"), QString(33, QLatin1Char('y')),
                               QString("dot.name"), QString("sl/ash")}) {
        check(!createProfile(bad, &error), "refused profile name " + bad);
    }
    same(strays(profilesRoot(), {"alt", longest}), QStringList(), "nothing else was created");

    list = listProfiles("fromconf");
    QStringList names;
    for (const ProfileInfo &p : list)
        names.append(p.name);
    same(names, QStringList({"default", "alt", "fromconf", longest}), "default first, the rest sorted");

    check(!profileSignedIn(alt), "not signed in without cookies");
    writeAll(alt + "/cookies", "secret");
    check(!profileSignedIn(alt), "not signed in with cookies alone (a fresh profile has them too)");
    writeAll(alt + "/identity", "someone");
    check(profileSignedIn(alt), "signed in with cookies and an identity");

    // A client's lock, held by another open file description.
    const QByteArray lockPath = QFile::encodeName(alt + "/.lock");
    const int fd = ::open(lockPath.constData(), O_RDWR | O_CREAT | O_CLOEXEC, 0600);
    check(fd >= 0 && ::flock(fd, LOCK_EX | LOCK_NB) == 0, "the test holds alt's lock");
    check(profileInUse(alt), "a held lock is in use");
    check(listProfiles()[1].inUse, "and listed as in use");
    check(!deleteProfile("alt", &error), "an in-use profile is not deleted");
    check(QFileInfo(alt).isDir() && QFileInfo::exists(alt + "/cookies"), "and is left whole");
    ::close(fd);
    check(!profileInUse(alt), "a released lock is not in use");
    const int again = ::open(lockPath.constData(), O_RDWR | O_CLOEXEC);
    check(again >= 0 && ::flock(again, LOCK_EX | LOCK_NB) == 0, "the check itself does not keep the lock");
    ::close(again);

    check(deleteProfile("alt", &error), "delete alt: " + error);
    check(!QFileInfo::exists(alt), "alt is gone");
    check(!deleteProfile("default", &error), "default cannot be deleted");
    check(!deleteProfile("nope", &error), "a missing profile is reported");
    check(!deleteProfile("../config", &error), "a path is not a profile");

    SettingsConf conf;
    conf.load(settingsConfPath());
    conf.set("INTOXICATED_PROFILE", longest);
    same(defaultProfileName(conf), longest, "settings.conf names the default profile");
    conf.set("INTOXICATED_PROFILE", "../x");
    same(defaultProfileName(conf), QString("default"), "an unusable name falls back to default");
}

void testSndstat() {
    const QString text = "Installed devices:\n"
                         "pcm0: <NVIDIA (0x00a5) (HDMI/DP 8ch)> (play)\n"
                         "pcm5: <Realtek ALC897 (Rear Analog)> (play/rec)\n"
                         "pcm7: <Realtek ALC897 (Internal Digital)> (play)\n"
                         "pcm8: <Harman International Inc JBL Quantum810 Wireless> (play/rec) default\n"
                         "pcm9: <Mic only> (rec)\n"
                         "No devices installed from userspace.\n";
    const QList<SoundDevice> devices = parseSndstat(text);
    same(devices.size(), 5, "five pcm lines");
    if (devices.size() == 5) {
        same(devices[0].name, QString("NVIDIA (0x00a5) (HDMI/DP 8ch)"), "a name with brackets in it");
        same(devices[0].node(), QString("/dev/dsp0"), "the node");
        check(devices[1].play && devices[1].record && !devices[1].isDefault, "play/rec");
        check(devices[3].isDefault && devices[3].unit == 8, "the default one");
        check(!devices[4].play && devices[4].record, "record only");
    }
}

// What `intoxicated --ssr-looks` prints, cut down to one knob of each kind
// and three looks (the client's own table is checked against its source by
// the runtime's tests).
const QByteArray kSsrLooks = R"({
  "default_look": "competitive",
  "knobs": [
    {"default": 0.4, "env": "INTOXICATED_SSR_INTENSITY", "kind": "number", "max": 1.0, "min": 0.0, "name": "intensity"},
    {"default": 1, "env": "INTOXICATED_SSR_UP_ONLY", "kind": "switch", "max": 1, "min": 0, "name": "up_only"},
    {"default": [1.0, 1.0, 1.0], "env": "INTOXICATED_SSR_TINT", "kind": "rgb", "max": 2.0, "min": 0.0, "name": "tint"},
    {"default": 32, "env": "INTOXICATED_SSR_STEPS", "kind": "whole", "max": 64, "min": 4, "name": "steps"},
    {"default": 0.06, "env": "INTOXICATED_SSR_THICKNESS", "kind": "number", "max": 1.0, "min": 0.005, "name": "thickness"}
  ],
  "look_env": "INTOXICATED_SSR_LOOK",
  "looks": [
    {"description": "Faint and soft.", "name": "competitive",
     "values": {"intensity": 0.4, "steps": 32, "thickness": 0.06, "tint": [1.0, 1.0, 1.0], "up_only": 1}},
    {"description": "Wet tarmac.", "name": "wet_road",
     "values": {"intensity": 0.55, "steps": 32, "thickness": 0.06, "tint": [0.92, 0.95, 1.0], "up_only": 1}},
    {"description": "Walls too.", "name": "glossy",
     "values": {"intensity": 0.4, "steps": 32, "thickness": 0.06, "tint": [1.0, 1.0, 1.0], "up_only": 0}}
  ],
  "switch": "INTOXICATED_SSR"
})";

void testSsrTable() {
    SsrTable table;
    QString error;
    check(parseSsrTable(kSsrLooks, &table, &error), "the looks parse: " + error);
    same(table.knobs.size(), 5, "five knobs");
    same(table.looks.size(), 3, "three looks");
    same(table.defaultLook, QString("competitive"), "the default look");
    if (table.knobs.size() == 5 && table.looks.size() == 3) {
        check(table.knob("tint")->kind == SsrKind::Rgb && table.knob("tint")->max == 2.0, "tint is a colour 0 to 2");
        check(table.knob("steps")->kind == SsrKind::Whole && table.knob("steps")->min == 4, "steps is whole from 4");
        check(table.knob("up_only")->kind == SsrKind::Switch, "up_only is a switch");
        same(table.knob("intensity")->env, QString("INTOXICATED_SSR_INTENSITY"), "a knob's variable");
        same(table.look("wet_road")->values.value("tint"), SsrValue({0.92, 0.95, 1.0}), "a look's colour");
        same(table.look("wet_road")->description, QString("Wet tarmac."), "a look's description");
        check(!table.knob("nope") && !table.look("nope"), "no such knob or look");
    }

    const auto refused = [](const QByteArray &json, const QString &what) {
        SsrTable t;
        QString why;
        check(!parseSsrTable(json, &t, &why) && !why.isEmpty(), "refused: " + what);
    };
    refused("not json", "not JSON");
    refused("[]", "not an object");
    refused(QByteArray(kSsrLooks).replace("\"switch\": \"INTOXICATED_SSR\"", "\"switch\": \"INTOXICATED_FPS\""),
            "another switch");
    refused(QByteArray(kSsrLooks).replace("\"kind\": \"whole\"", "\"kind\": \"curve\""), "an unknown kind");
    refused(QByteArray(kSsrLooks).replace("\"default_look\": \"competitive\"", "\"default_look\": \"shiny\""),
            "a default look that is not listed");
    refused(QByteArray(kSsrLooks).replace("\"intensity\": 0.55, ", ""), "a look missing a knob");
    refused(QByteArray(kSsrLooks).replace("\"tint\": [0.92, 0.95, 1.0]", "\"tint\": 0.92"), "a colour as one number");
    refused(QByteArray(kSsrLooks).replace("\"env\": \"INTOXICATED_SSR_STEPS\"", "\"env\": \"INTOXICATED_FPS\""),
            "a knob whose variable is not INTOXICATED_SSR_");
    refused(QByteArray(kSsrLooks).replace("\"env\": \"INTOXICATED_SSR_STEPS\"", "\"env\": \"INTOXICATED_SSR_LOOK\""),
            "a knob that would write the look's variable");
    refused(QByteArray(kSsrLooks).replace("\"name\": \"glossy\"", "\"name\": \"wet_road\""), "a look listed twice");
    refused(QByteArray(kSsrLooks).replace("\"name\": \"glossy\"", "\"name\": \"Glossy look\""), "a look name with capitals");

    same(ssrLookTitle("wet_road"), QString("Wet road"), "a look's title");
    same(ssrLookTitle("clean_mirror"), QString("Clean mirror"), "another look's title");
    same(ssrLookTitle("competitive"), QString("Competitive"), "a one-word title");
}

void testSsrValues() {
    SsrTable table;
    parseSsrTable(kSsrLooks, &table, nullptr);
    if (table.knobs.size() != 5)
        return;
    const SsrKnob &intensity = *table.knob("intensity");
    const SsrKnob &tint = *table.knob("tint");
    const SsrKnob &steps = *table.knob("steps");
    const SsrKnob &upOnly = *table.knob("up_only");
    const SsrKnob &thickness = *table.knob("thickness");
    const auto takes = [](const SsrKnob &k, const QString &text) { return parseSsrValue(k, text); };

    same(takes(intensity, "0.5").value_or(SsrValue()), SsrValue({0.5}), "a number in range");
    same(takes(intensity, " 1 ").value_or(SsrValue()), SsrValue({1.0}), "trimmed, and the top of the range");
    check(!takes(intensity, "1.5") && !takes(intensity, "-0.1"), "out of range is refused");
    check(!takes(intensity, "abc") && !takes(intensity, "") && !takes(intensity, "nan"), "not a number is refused");
    check(takes(thickness, "0.005") && !takes(thickness, "0.004"), "a range that does not start at 0");
    same(takes(steps, "20").value_or(SsrValue()), SsrValue({20.0}), "a whole number");
    check(takes(steps, "+8").has_value(), "a whole number with a plus, as the client takes it");
    check(!takes(steps, "3") && !takes(steps, "65") && !takes(steps, "20.5") && !takes(steps, "-8"),
          "whole numbers out of range or with a fraction are refused");
    check(takes(upOnly, "1") && takes(upOnly, "0"), "a switch takes 1 and 0");
    check(!takes(upOnly, "2") && !takes(upOnly, "true") && !takes(upOnly, "on"), "and nothing else");
    same(takes(tint, "0.5").value_or(SsrValue()), SsrValue({0.5, 0.5, 0.5}), "one number for all three colours");
    same(takes(tint, "1, 0.5 ,2").value_or(SsrValue()), SsrValue({1.0, 0.5, 2.0}), "r,g,b");
    check(!takes(tint, "1,2") && !takes(tint, "1,3,1") && !takes(tint, "1,1,1,1"), "a colour that does not fit");

    same(shortestFloat(0.4f), QString("0.4"), "0.4f is written as 0.4");
    same(shortestFloat(0.06f), QString("0.06"), "0.06f as 0.06");
    same(shortestFloat(1000.0f), QString("1000"), "a whole float without decimals");
    same(formatSsrValue(intensity, {0.1 + 0.2}), QString("0.3"), "the shortest text for a float");
    same(formatSsrValue(tint, {0.92, 0.95, 1.0}), QString("0.92,0.95,1"), "a colour as r,g,b");
    same(formatSsrValue(steps, {32.0}), QString("32"), "a whole number");
    same(formatSsrValue(upOnly, {0.0}), QString("0"), "a switch");
    same(formatSsrValue(thickness, {0.005}), QString("0.005"), "a small number");
}

void testSsrSettings() {
    SsrTable table;
    parseSsrTable(kSsrLooks, &table, nullptr);
    if (table.knobs.size() != 5)
        return;
    const SsrKnob &intensity = *table.knob("intensity");
    const SsrKnob &tint = *table.knob("tint");
    const SsrKnob &steps = *table.knob("steps");
    const SsrKnob &upOnly = *table.knob("up_only");
    const QString path = settingsConfPath();
    const QString dir = QFileInfo(path).absolutePath();
    QString error;
    const auto reloaded = [&] {
        SettingsConf c;
        c.load(path);
        return c;
    };

    writeAll(path, "# mine\nINTOXICATED_FPS=144\n");
    SettingsConf conf;
    conf.load(path);
    check(!ssrOn(conf), "reflections are off without the line");
    same(ssrLook(table, conf), QString("competitive"), "no look line is the default look");
    same(effectiveSsrValue(table, conf, intensity), SsrValue({0.4}), "the default look's value");
    check(ssrOverrides(table, conf).isEmpty(), "no overrides");

    // The switch.
    setSsrOn(conf, true);
    check(conf.save(&error), "save: " + error);
    same(readAll(path), QByteArray("# mine\nINTOXICATED_FPS=144\nINTOXICATED_SSR=1\n"), "on writes INTOXICATED_SSR=1");
    check(ssrOn(reloaded()), "and reads back as on");
    for (const char *off : {"0", "", "yes", "2"}) {
        SettingsConf c;
        c.set("INTOXICATED_SSR", off);
        check(!ssrOn(c), QStringLiteral("INTOXICATED_SSR=%1 is off").arg(off));
    }
    SettingsConf spaced;
    spaced.set("INTOXICATED_SSR", " 1 ");
    check(ssrOn(spaced), "the client trims the value");
    setSsrOn(conf, false);
    check(conf.save(&error), "save: " + error);
    same(readAll(path), QByteArray("# mine\nINTOXICATED_FPS=144\n"), "off removes the line and keeps the rest");
    setSsrOn(conf, true);

    // The look.
    check(applySsrLook(table, conf, "wet_road"), "pick wet_road");
    check(conf.save(&error), "save: " + error);
    same(readAll(path), QByteArray("# mine\nINTOXICATED_FPS=144\nINTOXICATED_SSR=1\nINTOXICATED_SSR_LOOK=wet_road\n"),
         "a look other than the default is written");
    conf = reloaded();
    same(ssrLook(table, conf), QString("wet_road"), "and read back");
    same(effectiveSsrValue(table, conf, intensity), SsrValue({0.55}), "its value without an override");
    same(effectiveSsrValue(table, conf, tint), SsrValue({0.92, 0.95, 1.0}), "its colour");
    check(applySsrLook(table, conf, "competitive"), "pick the default look");
    check(!conf.contains("INTOXICATED_SSR_LOOK"), "the default look removes the line");
    check(!applySsrLook(table, conf, "shiny"), "a name that is not a look is refused");
    check(!conf.contains("INTOXICATED_SSR_LOOK"), "and changes nothing");
    QString unknown;
    conf.set("INTOXICATED_SSR_LOOK", "shiny");
    same(ssrLook(table, conf, &unknown), QString("competitive"), "an unknown look starts from the default");
    same(unknown, QString("shiny"), "and is reported");
    conf.set("INTOXICATED_SSR_LOOK", " glossy ");
    same(ssrLook(table, conf, &unknown), QString("glossy"), "a look name is trimmed, as the client does");
    check(unknown.isEmpty(), "and is not reported");
    same(effectiveSsrValue(table, conf, upOnly), SsrValue({0.0}), "glossy's switch");

    // A knob's override.
    check(setSsrKnob(conf, intensity, {0.7}), "set intensity");
    check(setSsrKnob(conf, tint, {0.5, 1.0, 1.5}), "set the tint");
    check(setSsrKnob(conf, steps, {20.0}), "set steps");
    check(setSsrKnob(conf, upOnly, {1.0}), "set up_only");
    check(!setSsrKnob(conf, intensity, {1.5}), "out of range is refused");
    check(!setSsrKnob(conf, tint, {0.5}), "a colour needs three values");
    check(!setSsrKnob(conf, steps, {70.0}), "a whole number out of range is refused");
    check(conf.save(&error), "save: " + error);
    same(readAll(path),
         QByteArray("# mine\nINTOXICATED_FPS=144\nINTOXICATED_SSR=1\nINTOXICATED_SSR_LOOK= glossy \n"
                    "INTOXICATED_SSR_INTENSITY=0.7\nINTOXICATED_SSR_TINT=0.5,1,1.5\nINTOXICATED_SSR_STEPS=20\n"
                    "INTOXICATED_SSR_UP_ONLY=1\n"),
         "each override is one line, as the client reads it");
    conf = reloaded();
    same(effectiveSsrValue(table, conf, intensity), SsrValue({0.7}), "an override wins over the look");
    same(effectiveSsrValue(table, conf, upOnly), SsrValue({1.0}), "also for a switch");
    same(ssrOverrides(table, conf), QStringList({"intensity", "up_only", "tint", "steps"}), "the overrides, in knob order");
    check(setSsrKnob(conf, intensity, {0.25}), "set intensity again");
    same(conf.value("INTOXICATED_SSR_INTENSITY").value_or(""), QString("0.25"), "the line is replaced");

    resetSsrKnob(conf, intensity);
    check(!conf.contains("INTOXICATED_SSR_INTENSITY"), "reset removes the override");
    same(effectiveSsrValue(table, conf, intensity), SsrValue({0.4}), "and the look's value is back");
    check(conf.save(&error), "save: " + error);
    check(!readAll(path).contains("INTOXICATED_SSR_INTENSITY"), "also in the file");

    // Overrides the client would not take, or blank ones.
    conf.set("INTOXICATED_SSR_INTENSITY", "lots");
    conf.set("INTOXICATED_SSR_THICKNESS", "  ");
    check(ssrOverride(conf, intensity).has_value(), "a bad override is still an override");
    same(effectiveSsrValue(table, conf, intensity), SsrValue({0.4}), "but the client uses the look's value");
    check(!ssrOverride(conf, *table.knob("thickness")), "a blank line is no override");

    // Picking a look removes every override, duplicates and bad ones too.
    writeAll(path, "INTOXICATED_SSR=1\nINTOXICATED_SSR_STEPS=8\n# keep\nINTOXICATED_SSR_STEPS=12\n"
                   "INTOXICATED_SSR_INTENSITY=lots\nINTOXICATED_SSR_TINT=1,1,1\nINTOXICATED_SSR_LOOK=glossy\n"
                   "INTOXICATED_SSRX=1\n");
    conf = reloaded();
    same(ssrOverrides(table, conf), QStringList({"intensity", "tint", "steps"}), "three overrides");
    check(applySsrLook(table, conf, "wet_road"), "pick wet_road over them");
    check(conf.save(&error), "save: " + error);
    same(readAll(path), QByteArray("INTOXICATED_SSR=1\n# keep\nINTOXICATED_SSR_LOOK=wet_road\nINTOXICATED_SSRX=1\n"),
         "every override is gone, the rest kept");
    conf = reloaded();
    check(applySsrLook(table, conf, "competitive"), "and the default look");
    check(conf.save(&error), "save: " + error);
    same(readAll(path), QByteArray("INTOXICATED_SSR=1\n# keep\nINTOXICATED_SSRX=1\n"), "leaves no look line");
    same(strays(dir, {"settings.conf"}), QStringList(), "no temporary file left beside settings.conf");
    QFile::remove(path);
}

// readSsrTable runs `intoxicated --ssr-looks`: a fake launcher on PATH, in
// the scratch directory.
void testSsrLauncher(const QString &scratch) {
    const QString bin = scratch + "/bin";
    QDir().mkpath(bin);
    writeAll(scratch + "/looks.json", kSsrLooks);
    const QString launcher = bin + "/intoxicated";
    const auto fake = [&](const QByteArray &body) {
        writeAll(launcher, "#!/bin/sh\n" + body);
        QFile::setPermissions(launcher, QFileDevice::ReadOwner | QFileDevice::WriteOwner | QFileDevice::ExeOwner);
    };
    const QByteArray savedPath = qgetenv("PATH");
    qputenv("PATH", QFile::encodeName(bin) + ":" + savedPath);
    QString error;
    fake("[ \"$1\" = --ssr-looks ] && [ $# -eq 1 ] && exec cat '" + QFile::encodeName(scratch) + "/looks.json'\nexit 7\n");
    same(launcherPath(), launcher, "the fake launcher is the one found");
    const auto table = readSsrTable(&error);
    check(table.has_value(), "the looks come from intoxicated --ssr-looks: " + error);
    if (table)
        same(table->looks.size(), 3, "all of them");

    fake("echo '{\"looks\": []}'\n");
    check(!readSsrTable(&error), "something else is refused");
    check(error.startsWith("intoxicated --ssr-looks printed something else"), "and said: " + error);

    fake("echo 'intoxicated: target/release/intoxicated-run is not built' >&2\nexit 1\n");
    check(!readSsrTable(&error), "a failed launcher is reported");
    check(error.contains("is not built"), "with what it said: " + error);
    qputenv("PATH", savedPath);
}

// What `intoxicated --shader-looks` prints, cut down: the reflections with
// one knob, the depth of field and the bloom with two each, and three modes.
const QByteArray kShaderLooks = R"json({
  "effects": [
    {"name": "ssr", "title": "Reflections (SSR)", "summary": "Reflections.",
     "switch": "INTOXICATED_SSR", "look_env": "INTOXICATED_SSR_LOOK", "default_look": "competitive",
     "knobs": [{"default": 0.4, "env": "INTOXICATED_SSR_INTENSITY", "kind": "number", "max": 1.0, "min": 0.0, "name": "intensity"}],
     "looks": [{"description": "Faint.", "name": "competitive", "values": {"intensity": 0.4}}]},
    {"name": "dof", "title": "Depth of field", "summary": "Blur.",
     "switch": "INTOXICATED_DOF", "look_env": "INTOXICATED_DOF_LOOK", "default_look": "cinematic",
     "knobs": [{"default": 8, "env": "INTOXICATED_DOF_STRENGTH", "kind": "number", "max": 32, "min": 0, "name": "strength"},
               {"default": 0, "env": "INTOXICATED_DOF_NEAR_BLUR", "kind": "switch", "max": 1, "min": 0, "name": "near_blur"}],
     "looks": [{"description": "Soft background.", "name": "cinematic", "values": {"strength": 8, "near_blur": 0}},
               {"description": "Strong.", "name": "portrait", "values": {"strength": 14, "near_blur": 1}}]},
    {"name": "bloom", "title": "Bloom", "summary": "Glow.",
     "switch": "INTOXICATED_BLOOM", "look_env": "INTOXICATED_BLOOM_LOOK", "default_look": "soft",
     "knobs": [{"default": 0.35, "env": "INTOXICATED_BLOOM_INTENSITY", "kind": "number", "max": 2, "min": 0, "name": "intensity"},
               {"default": [1, 1, 1], "env": "INTOXICATED_BLOOM_TINT", "kind": "rgb", "max": 2, "min": 0, "name": "tint"}],
     "looks": [{"description": "Soft.", "name": "soft", "values": {"intensity": 0.35, "tint": [1, 1, 1]}},
               {"description": "Neon.", "name": "neon", "values": {"intensity": 0.7, "tint": [1, 1, 1]}}]}
  ],
  "mode_env": "INTOXICATED_SHADERS_MODE",
  "modes": [
    {"name": "off", "title": "Off", "description": "Nothing.",
     "effects": {"ssr": {"on": false, "look": "competitive"}, "dof": {"on": false, "look": "cinematic"},
                 "bloom": {"on": false, "look": "soft"}}},
    {"name": "competitive", "title": "Competitive", "description": "Playable.",
     "effects": {"ssr": {"on": true, "look": "competitive"}, "dof": {"on": false, "look": "cinematic"},
                 "bloom": {"on": true, "look": "soft"}}},
    {"name": "cinematic", "title": "Cinematic", "description": "Clips.",
     "effects": {"ssr": {"on": true, "look": "competitive"}, "dof": {"on": true, "look": "portrait"},
                 "bloom": {"on": true, "look": "neon"}}}
  ]
})json";

void testShaderTables() {
    QList<SsrTable> tables;
    QString error;
    check(parseShaderTables(kShaderLooks, &tables, &error), "the effects parse: " + error);
    same(tables.size(), 3, "three effects");
    if (tables.size() != 3)
        return;
    same(tables[0].name, QString("ssr"), "in the client's order");
    same(tables[1].title, QString("Depth of field"), "an effect's title");
    same(tables[2].summary, QString("Glow."), "an effect's summary");
    same(tables[1].switchEnv, QString("INTOXICATED_DOF"), "an effect's switch");
    same(tables[2].lookEnv, QString("INTOXICATED_BLOOM_LOOK"), "an effect's look variable");
    same(tables[1].defaultLook, QString("cinematic"), "an effect's default look");
    check(tables[2].knob("tint") && tables[2].knob("tint")->kind == SsrKind::Rgb, "the bloom's tint is a colour");
    check(!tables[1].knob("intensity"), "the depth of field has no intensity of its own");
    SsrTable ssrOnly;
    parseSsrTable(kSsrLooks, &ssrOnly, nullptr);
    same(ssrOnly.switchEnv, QString("INTOXICATED_SSR"), "--ssr-looks is the reflections' table");
    same(ssrOnly.lookEnv, QString("INTOXICATED_SSR_LOOK"), "with their look variable");

    const auto refused = [](const QByteArray &json, const QString &what) {
        QList<SsrTable> t;
        QString why;
        check(!parseShaderTables(json, &t, &why) && !why.isEmpty(), "refused: " + what + " (" + why + ")");
    };
    refused("not json", "not JSON");
    refused("{\"effects\": []}", "no effects");
    refused(QByteArray(kShaderLooks).replace("\"name\": \"bloom\"", "\"name\": \"dof\""), "an effect listed twice");
    refused(QByteArray(kShaderLooks).replace("\"title\": \"Bloom\"", "\"title\": \"\""), "an effect without a title");
    refused(QByteArray(kShaderLooks).replace("\"look_env\": \"INTOXICATED_DOF_LOOK\"", "\"look_env\": \"INTOXICATED_SSR_LOOK\""),
            "a look variable that is not the switch's");
    refused(QByteArray(kShaderLooks).replace("\"switch\": \"INTOXICATED_BLOOM\", \"look_env\": \"INTOXICATED_BLOOM_LOOK\"",
                                             "\"switch\": \"INTOXICATED_DOF\", \"look_env\": \"INTOXICATED_DOF_LOOK\""),
            "two effects with one switch");
    refused(QByteArray(kShaderLooks).replace("\"env\": \"INTOXICATED_DOF_STRENGTH\"", "\"env\": \"INTOXICATED_SSR_STRENGTH\""),
            "a knob with another effect's prefix");
    refused(QByteArray(kShaderLooks).replace("\"switch\": \"INTOXICATED_SSR\"", "\"switch\": \"PATH\""),
            "a switch that is not an Intoxicated setting");
    refused(QByteArray(kShaderLooks).replace("\"default_look\": \"soft\"", "\"default_look\": \"glowy\""),
            "a default look that is not listed");
}

void testEffectSettings() {
    QList<SsrTable> tables;
    parseShaderTables(kShaderLooks, &tables, nullptr);
    if (tables.size() != 3)
        return;
    const SsrTable &dof = tables[1];
    const SsrTable &bloom = tables[2];
    const QString path = settingsConfPath();
    const auto reloaded = [&] {
        SettingsConf c;
        c.load(path);
        return c;
    };
    QString error;
    writeAll(path, "INTOXICATED_SSR=1\n");
    SettingsConf conf = reloaded();
    check(!effectOn(dof.switchEnv, conf) && !effectOn(bloom.switchEnv, conf), "depth of field and bloom start off");
    check(effectOn(kSsrSetting, conf), "the reflections' switch is their own");
    setEffectOn(dof.switchEnv, conf, true);
    setEffectOn(bloom.switchEnv, conf, true);
    check(applySsrLook(dof, conf, "portrait"), "pick a depth of field look");
    check(setSsrKnob(conf, *bloom.knob("tint"), {1.0, 0.9, 0.8}), "tint the bloom");
    check(setSsrKnob(conf, *dof.knob("strength"), {12.0}), "set the strength");
    check(!setSsrKnob(conf, *dof.knob("strength"), {40.0}), "a strength out of range is refused");
    check(conf.save(&error), "save: " + error);
    same(readAll(path),
         QByteArray("INTOXICATED_SSR=1\nINTOXICATED_DOF=1\nINTOXICATED_BLOOM=1\nINTOXICATED_DOF_LOOK=portrait\n"
                    "INTOXICATED_BLOOM_TINT=1,0.9,0.8\nINTOXICATED_DOF_STRENGTH=12\n"),
         "each effect writes its own variables");
    conf = reloaded();
    same(ssrLook(dof, conf), QString("portrait"), "the look reads back");
    same(ssrLook(bloom, conf), QString("soft"), "another effect keeps its default look");
    same(effectiveSsrValue(dof, conf, *dof.knob("near_blur")), SsrValue({1.0}), "the look's switch");
    same(effectiveSsrValue(dof, conf, *dof.knob("strength")), SsrValue({12.0}), "the override");
    same(ssrOverrides(dof, conf), QStringList({"strength"}), "only the depth of field's own overrides");
    check(applySsrLook(dof, conf, "cinematic"), "back to the default look");
    setEffectOn(bloom.switchEnv, conf, false);
    check(conf.save(&error), "save: " + error);
    same(readAll(path), QByteArray("INTOXICATED_SSR=1\nINTOXICATED_DOF=1\nINTOXICATED_BLOOM_TINT=1,0.9,0.8\n"),
         "the default look and an override of the depth of field are gone, the bloom's tint kept");
    QFile::remove(path);
}

void testShaderModes() {
    QList<SsrTable> tables;
    parseShaderTables(kShaderLooks, &tables, nullptr);
    QList<ShaderMode> modes;
    QString error;
    check(parseShaderModes(kShaderLooks, tables, &modes, &error), "the modes parse: " + error);
    same(modes.size(), 3, "three modes");
    if (tables.size() != 3 || modes.size() != 3)
        return;
    same(modes[1].title, QString("Competitive"), "a mode's title");
    check(modes[2].effects.value("dof") == qMakePair(true, QString("portrait")), "a mode's switch and look");
    QList<ShaderMode> none;
    check(parseShaderModes(QByteArray(kShaderLooks).replace("\"modes\"", "\"later\""), tables, &none, &error) &&
              none.isEmpty(),
          "a client without modes lists none");
    const auto refused = [&](const QByteArray &json, const QString &what) {
        QList<ShaderMode> m;
        QString why;
        check(!parseShaderModes(json, tables, &m, &why) && !why.isEmpty(), "refused: " + what + " (" + why + ")");
    };
    refused(QByteArray(kShaderLooks).replace("\"look\": \"portrait\"", "\"look\": \"blurry\""), "a look of no effect");
    refused(QByteArray(kShaderLooks).replace("\"name\": \"cinematic\", \"title\"", "\"name\": \"off\", \"title\""),
            "a mode listed twice");
    refused(QByteArray(kShaderLooks).replace("\"mode_env\": \"INTOXICATED_SHADERS_MODE\"", "\"mode_env\": \"PATH\""),
            "another variable");

    const QString path = settingsConfPath();
    const auto reloaded = [&] {
        SettingsConf c;
        c.load(path);
        return c;
    };
    writeAll(path, "");
    SettingsConf conf = reloaded();
    same(currentShaderMode(tables, modes, conf), QString("off"), "nothing set is Off");
    check(applyShaderMode(tables, modes, conf, "cinematic"), "pick Cinematic");
    check(!applyShaderMode(tables, modes, conf, "fancy"), "a name that is no mode is refused");
    check(conf.save(&error), "save: " + error);
    same(readAll(path),
         QByteArray("INTOXICATED_SSR=1\nINTOXICATED_DOF=1\nINTOXICATED_DOF_LOOK=portrait\nINTOXICATED_BLOOM=1\n"
                    "INTOXICATED_BLOOM_LOOK=neon\n"),
         "a mode is written as every effect's own switch and look");
    conf = reloaded();
    same(currentShaderMode(tables, modes, conf), QString("cinematic"), "and reads back as the mode");
    setSsrKnob(conf, *tables[2].knob("intensity"), {1.0});
    same(currentShaderMode(tables, modes, conf), QString(), "fine tuning an effect that is on is Custom");
    check(applyShaderMode(tables, modes, conf, "competitive"), "pick Competitive");
    check(conf.save(&error), "save: " + error);
    same(readAll(path), QByteArray("INTOXICATED_SSR=1\nINTOXICATED_BLOOM=1\n"),
         "the looks back at their defaults, the depth of field off, the fine tuning gone");
    conf = reloaded();
    same(currentShaderMode(tables, modes, conf), QString("competitive"), "Competitive");
    setEffectOn(tables[1].switchEnv, conf, true);
    same(currentShaderMode(tables, modes, conf), QString(), "one more effect on is Custom");
    check(applyShaderMode(tables, modes, conf, "off"), "pick Off");
    same(conf.text(), QString(), "Off writes nothing");
    setSsrKnob(conf, *tables[2].knob("intensity"), {1.0});
    same(currentShaderMode(tables, modes, conf), QString("off"), "fine tuning of an effect that is off is still Off");

    // A hand-written mode line: what it asks for where an effect's own line
    // is unset, written out as the effects' lines.
    writeAll(path, "INTOXICATED_SHADERS_MODE=cinematic\nINTOXICATED_SSR=0\nINTOXICATED_BLOOM_LOOK=soft\n");
    conf = reloaded();
    same(currentShaderMode(tables, modes, conf), QString(), "the mode with the reflections off is Custom");
    check(expandShaderMode(tables, modes, conf), "the mode line is expanded");
    same(conf.text(), QString("INTOXICATED_SSR=0\nINTOXICATED_BLOOM_LOOK=soft\nINTOXICATED_DOF=1\nINTOXICATED_DOF_LOOK=portrait\n"
                              "INTOXICATED_BLOOM=1\n"),
         "an effect's own lines win, the rest come from the mode");
    check(!expandShaderMode(tables, modes, conf), "and only once");
    writeAll(path, "INTOXICATED_SHADERS_MODE=competitive\n");
    same(currentShaderMode(tables, modes, reloaded()), QString("competitive"), "a mode line alone is that mode");
    writeAll(path, "INTOXICATED_SHADERS_MODE=fancy\n");
    conf = reloaded();
    check(expandShaderMode(tables, modes, conf) && conf.text().isEmpty(), "a line naming no mode is dropped");
    QFile::remove(path);
}

// The lens and the sharpen as the client lists them, cut down to a knob or
// two, after one reflections knob, and a mode that names all three.
const QByteArray kFiveLooks = R"json({
  "effects": [
    {"name": "ssr", "title": "Reflections (SSR)", "summary": "Reflections.",
     "switch": "INTOXICATED_SSR", "look_env": "INTOXICATED_SSR_LOOK", "default_look": "competitive",
     "knobs": [{"default": 0.4, "env": "INTOXICATED_SSR_INTENSITY", "kind": "number", "max": 1.0, "min": 0.0, "name": "intensity"}],
     "looks": [{"description": "Faint.", "name": "competitive", "values": {"intensity": 0.4}}]},
    {"name": "lens", "title": "Lens", "summary": "Like a camera lens.",
     "switch": "INTOXICATED_LENS", "look_env": "INTOXICATED_LENS_LOOK", "default_look": "subtle",
     "knobs": [{"default": 1.5, "env": "INTOXICATED_LENS_ABERRATION", "kind": "number", "max": 16.0, "min": 0.0, "name": "aberration"},
               {"default": 0.15, "env": "INTOXICATED_LENS_HALO", "kind": "number", "max": 2.0, "min": 0.0, "name": "halo"}],
     "looks": [{"description": "Faint.", "name": "subtle", "values": {"aberration": 1.5, "halo": 0.15}},
               {"description": "For clips.", "name": "prism", "values": {"aberration": 5.0, "halo": 0.7}}]},
    {"name": "sharpen", "title": "Sharpen", "summary": "Crisper.",
     "switch": "INTOXICATED_SHARPEN", "look_env": "INTOXICATED_SHARPEN_LOOK", "default_look": "light",
     "knobs": [{"default": 0.5, "env": "INTOXICATED_SHARPEN_STRENGTH", "kind": "number", "max": 3.0, "min": 0.0, "name": "strength"},
               {"default": 1, "env": "INTOXICATED_SHARPEN_DEPTH_AWARE", "kind": "switch", "max": 1, "min": 0, "name": "depth_aware"}],
     "looks": [{"description": "Light.", "name": "light", "values": {"strength": 0.5, "depth_aware": 1}},
               {"description": "Crunchy.", "name": "crunchy", "values": {"strength": 2.0, "depth_aware": 1}}]}
  ],
  "mode_env": "INTOXICATED_SHADERS_MODE",
  "modes": [
    {"name": "cinematic", "title": "Cinematic", "description": "Clips.",
     "effects": {"ssr": {"on": true, "look": "competitive"}, "lens": {"on": true, "look": "prism"},
                 "sharpen": {"on": true, "look": "crunchy"}}}
  ]
})json";

void testLensAndSharpen() {
    QList<SsrTable> tables;
    QList<ShaderMode> modes;
    QString error;
    check(parseShaderTables(kFiveLooks, &tables, &error), "the lens and the sharpen parse: " + error);
    check(parseShaderModes(kFiveLooks, tables, &modes, &error), "and a mode naming them: " + error);
    if (tables.size() != 3 || modes.size() != 1)
        return;
    same(tables[1].switchEnv, QString("INTOXICATED_LENS"), "the lens's switch");
    same(tables[2].lookEnv, QString("INTOXICATED_SHARPEN_LOOK"), "the sharpen's look variable");
    check(tables[2].knob("depth_aware") && tables[2].knob("depth_aware")->kind == SsrKind::Switch,
          "depth aware is a switch");
    SettingsConf conf;
    check(applyShaderMode(tables, modes, conf, "cinematic"), "Cinematic with the lens and the sharpen");
    same(conf.text(), QString("INTOXICATED_SSR=1\nINTOXICATED_LENS=1\nINTOXICATED_LENS_LOOK=prism\nINTOXICATED_SHARPEN=1\n"
                              "INTOXICATED_SHARPEN_LOOK=crunchy\n"),
         "their switches and looks");
    check(setSsrKnob(conf, *tables[1].knob("halo"), {0.4}), "a halo of 0.4");
    check(!setSsrKnob(conf, *tables[1].knob("aberration"), {20.0}), "an aberration out of range is refused");
    check(!setSsrKnob(conf, *tables[2].knob("depth_aware"), {2.0}), "depth aware takes 0 or 1");
    same(effectiveSsrValue(tables[2], conf, *tables[2].knob("strength")), SsrValue({2.0}), "crunchy's strength");
    same(currentShaderMode(tables, modes, conf), QString(), "tuned is Custom");

    // The depth of field's focus mode as named choices.
    SsrKnob focus;
    focus.name = "focus_mode";
    focus.kind = SsrKind::Whole;
    focus.min = 0;
    focus.max = 2;
    same(knobChoices("dof", focus), QStringList({"Fixed distance", "Character", "Past the character"}),
         "three named focus modes");
    focus.max = 3;
    check(knobChoices("dof", focus).isEmpty(), "a range that no longer fits the names gets a slider");
    focus.max = 2;
    check(knobChoices("bloom", focus).isEmpty(), "only the depth of field's");
    SsrKnob strength = focus;
    strength.name = "strength";
    check(knobChoices("dof", strength).isEmpty(), "and only its focus mode");
}

// The ray-traced reflections: their own switch only, never a look's.
void testRayTracing() {
    const QString path = settingsConfPath();
    const auto reloaded = [&] {
        SettingsConf c;
        c.load(path);
        return c;
    };
    QString error;
    writeAll(path, "INTOXICATED_SSR=1\n");
    SettingsConf conf = reloaded();
    check(!rtOn(conf), "ray tracing starts off");
    QList<SsrTable> tables;
    parseShaderTables(kShaderLooks, &tables, nullptr);
    for (const SsrTable &t : tables) {
        for (const SsrLook &look : t.looks) {
            check(applySsrLook(t, conf, look.name), "apply " + look.name);
            check(!rtOn(conf) && !conf.value(kRtSetting), look.name + " does not turn ray tracing on");
        }
    }
    setRtOn(conf, true);
    check(conf.save(&error), "save: " + error);
    check(readAll(path).endsWith("INTOXICATED_RT=1\n"), "on writes INTOXICATED_RT=1");
    conf = reloaded();
    check(rtOn(conf), "and reads back as on");
    for (const SsrTable &t : tables) {
        for (const SsrLook &look : t.looks)
            applySsrLook(t, conf, look.name);
    }
    check(rtOn(conf), "no look turns it off either");
    for (const char *off : {"0", "", "yes"}) {
        SettingsConf c;
        c.set(kRtSetting, off);
        check(!rtOn(c), QStringLiteral("INTOXICATED_RT=%1 is off").arg(off));
    }
    setRtOn(conf, false);
    check(conf.save(&error), "save: " + error);
    check(!readAll(path).contains("INTOXICATED_RT"), "off removes the line");
    const QStringList warnings = rtWarnings();
    const QString all = warnings.join(QLatin1Char(' '));
    for (const char *word : {"replaces", "textures", "leaderboards", "flicker", "never drawn", "1.6 GB", "3 to 6 ms",
                             "no hardware ray tracing", "RTX 4070 Ti", "620.70.06"})
        check(all.contains(QLatin1String(word)), QStringLiteral("the warnings say %1").arg(word));
    QFile::remove(path);
}

// readShaderTables runs `intoxicated --shader-looks`.
void testEffectsHotkey() {
    const QString path = settingsConfPath();
    const auto reloaded = [&] {
        SettingsConf c;
        c.load(path);
        return c;
    };
    QString error;
    writeAll(path, "INTOXICATED_SHADERS_MODE=competitive\n");
    SettingsConf conf = reloaded();
    check(!effectsHotkeyOn(conf), "the effects hotkey starts off");
    setEffectsHotkeyOn(conf, true);
    check(conf.save(&error), "save: " + error);
    same(readAll(path), QByteArray("INTOXICATED_SHADERS_MODE=competitive\nINTOXICATED_EFFECTS_HOTKEY=1\n"),
         "on writes INTOXICATED_EFFECTS_HOTKEY=1 and leaves the mode line alone");
    conf = reloaded();
    check(effectsHotkeyOn(conf), "and reads back on");
    setEffectsHotkeyOn(conf, false);
    check(conf.save(&error), "save: " + error);
    same(readAll(path), QByteArray("INTOXICATED_SHADERS_MODE=competitive\n"), "off removes the line");
    // Hand-written values, as the client reads them.
    for (const char *on : {"1", "F9", "f10", "F12", " F1 "}) {
        writeAll(path, QByteArray("INTOXICATED_EFFECTS_HOTKEY=") + on + "\n");
        check(effectsHotkeyOn(reloaded()), QString("%1 is on").arg(on));
    }
    for (const char *off : {"", "0", "F11", "F13", "F0", "2", "yes", "F"}) {
        writeAll(path, QByteArray("INTOXICATED_EFFECTS_HOTKEY=") + off + "\n");
        check(!effectsHotkeyOn(reloaded()), QString("%1 is off").arg(off));
    }
    // On keeps a key name the client takes, and replaces one it does not.
    writeAll(path, "INTOXICATED_EFFECTS_HOTKEY=F10\n");
    conf = reloaded();
    setEffectsHotkeyOn(conf, true);
    check(conf.save(&error), "save: " + error);
    same(readAll(path), QByteArray("INTOXICATED_EFFECTS_HOTKEY=F10\n"), "on keeps F10");
    writeAll(path, "INTOXICATED_EFFECTS_HOTKEY=F11\n");
    conf = reloaded();
    setEffectsHotkeyOn(conf, true);
    check(conf.save(&error), "save: " + error);
    same(readAll(path), QByteArray("INTOXICATED_EFFECTS_HOTKEY=1\n"), "on replaces F11 with 1");
    QFile::remove(path);
}

void testShaderLauncher(const QString &scratch) {
    const QString bin = scratch + "/bin2";
    QDir().mkpath(bin);
    writeAll(scratch + "/shaders.json", kShaderLooks);
    const QString launcher = bin + "/intoxicated";
    writeAll(launcher, "#!/bin/sh\n[ \"$1\" = --shader-looks ] && [ $# -eq 1 ] && exec cat '" + QFile::encodeName(scratch) +
                           "/shaders.json'\nexit 7\n");
    QFile::setPermissions(launcher, QFileDevice::ReadOwner | QFileDevice::WriteOwner | QFileDevice::ExeOwner);
    const QByteArray savedPath = qgetenv("PATH");
    qputenv("PATH", QFile::encodeName(bin) + ":" + savedPath);
    QString error;
    QList<ShaderMode> modes;
    const auto tables = readShaderTables(&error, &modes);
    check(tables.has_value(), "the effects come from intoxicated --shader-looks: " + error);
    if (tables)
        same(tables->size(), 3, "all of them");
    same(modes.size(), 3, "and the modes");
    bool unavailable = true;
    check(readShaderTables(&error, nullptr, &unavailable).has_value() && !unavailable,
          "a client with the effects has them available");
    writeAll(launcher, "#!/bin/sh\necho '{\"effects\": 1}'\n");
    check(!readShaderTables(&error, nullptr, &unavailable), "something else is refused");
    check(error.startsWith("intoxicated --shader-looks printed something else"), "and said: " + error);
    check(!unavailable, "which is not the effects being left out");

    // A client built without the visual effects, as the runtime prints it.
    const QByteArray without = "{\n  \"available\": false,\n  \"reason\": \"built without visual effects\",\n"
                               "  \"how_to_add\": \"run install.sh with --effects (intoxicated --update --effects)\"\n}\n";
    check(effectsUnavailable(without), "available false is the effects left out");
    check(!effectsUnavailable(kShaderLooks), "a table is not");
    check(!effectsUnavailable("{\"available\": \"no\"}"), "only a false counts");
    check(rayTracingBuilt("{\"available\": true, \"ray_tracing\": true}"), "ray_tracing true is the ray tracing built in");
    check(!rayTracingBuilt(kShaderLooks), "a table without it is built without");
    check(!rayTracingBuilt("{\"ray_tracing\": \"yes\"}"), "only a true counts");
    check(!effectsUnavailable("not json"), "nor anything that is not JSON");
    writeAll(scratch + "/without.json", without);
    writeAll(launcher, "#!/bin/sh\n[ \"$1\" = --shader-looks ] && [ $# -eq 1 ] && exec cat '" + QFile::encodeName(scratch) +
                           "/without.json'\nexit 7\n");
    QList<ShaderMode> noModes;
    check(!readShaderTables(&error, &noModes, &unavailable), "no tables from a client without the effects");
    check(unavailable, "and it says they are unavailable");
    check(noModes.isEmpty(), "and no modes");
    check(error.contains(kAddEffectsCommand), "with how to add them: " + error);
    // Without asking for it, still refused, with the same word.
    check(!readShaderTables(&error), "refused without the flag too");
    check(error.contains("built without visual effects"), "and said: " + error);
    qputenv("PATH", savedPath);
}

void testMacros() {
    same(macrosPath("alt"), profileDir("alt") + "/macros.json", "macros.json path");

    // The key table names a code both ways, and an unknown code gets a label.
    same(keyEvdev("W"), 17, "W is evdev 17");
    same(keyLabel(17), QString("W"), "and back");
    same(keyLabel(200), QString("Key 200"), "a code not in the table still has a label");
    same(keyEvdev("Nope"), -1, "a label not in the table has no code");

    const QString path = macrosPath("default");
    MacrosFile missing = loadMacros(path);
    check(!missing.exists && missing.error.isEmpty() && missing.macros.isEmpty(), "a missing macros.json is empty");

    // A full document, and a bad macro that is skipped rather than fatal.
    writeAll(path, R"({"intoxicated-macros":1,"macros":[
        {"name":"Rapid fire","enabled":true,"swallow":true,"repeat":true,
         "trigger":{"key":33,"ctrl":true},
         "steps":[{"type":"tap","key":57},{"type":"wait","ms":40},
                  {"type":"click","x":640,"y":360,"button":2},{"type":"text","text":"gg"}]},
        {"name":"no steps","trigger":{"key":34},"steps":[]},
        {"name":"Spin","trigger":{"key":35},"steps":[{"type":"move","x":10,"y":20},{"type":"scroll","x":1,"y":2,"detents":-1}]}
    ]})");
    MacrosFile file = loadMacros(path);
    check(file.exists && file.error.isEmpty(), "macros.json loads: " + file.error);
    same(file.macros.size(), 2, "the two usable macros are kept");
    same(file.skipped.size(), 1, "the empty one is skipped, not fatal");
    if (file.macros.size() == 2) {
        const MacroDef &m = file.macros[0];
        same(m.name, QString("Rapid fire"), "the name");
        check(m.enabled && m.swallow && m.repeat, "its switches");
        check(m.triggerEvdev == 33 && m.triggerCtrl && !m.triggerShift, "its trigger");
        same(m.steps.size(), 4, "its steps");
        check(m.steps[0].kind == StepKind::Tap && m.steps[0].evdev == 57, "a tap");
        check(m.steps[1].kind == StepKind::Wait && m.steps[1].ms == 40, "a wait");
        check(m.steps[2].kind == StepKind::Click && m.steps[2].button == 2 && m.steps[2].x == 640, "a right click");
        check(m.steps[3].kind == StepKind::Text && m.steps[3].text == "gg", "typed text");
    }

    // Round trip: what loads saves and loads back the same.
    QString error;
    check(saveMacros(path, file.macros, &error), "macros.json saves: " + error);
    MacrosFile back = loadMacros(path);
    same(back.macros.size(), 2, "the same count comes back");
    check(back.skipped.isEmpty(), "and nothing is skipped the second time");
    same(strays(QFileInfo(path).absolutePath(), {"macros.json"}), QStringList(), "no temporary file is left");
    if (back.macros.size() == 2 && file.macros.size() == 2) {
        const MacroStep &a = file.macros[0].steps[2];
        const MacroStep &b = back.macros[0].steps[2];
        check(a.kind == b.kind && a.button == b.button && a.x == b.x && a.y == b.y, "a click round trips");
    }

    // checkMacro names what is missing.
    MacroDef empty;
    check(!checkMacro(empty).isEmpty(), "a blank macro is refused");
    MacroDef named;
    named.name = "x";
    check(checkMacro(named).contains("trigger"), "a macro with no trigger key is refused");
    named.triggerEvdev = 33;
    check(checkMacro(named).contains("step"), "a macro with no steps is refused");
    named.steps.append(MacroStep{});
    named.steps[0].kind = StepKind::Tap;
    check(checkMacro(named).contains("key"), "a key step with no key is refused");
    named.steps[0].evdev = 57;
    check(checkMacro(named).isEmpty(), "a complete macro passes");

    // A file that is not a usable object is reported and never written over.
    for (const QByteArray &broken : {QByteArray("not json"), QByteArray("[1, 2]"),
                                     QByteArray("{\"macros\": 5}")}) {
        writeAll(path, broken);
        MacrosFile f = loadMacros(path);
        check(!f.error.isEmpty() && f.macros.isEmpty(), "broken macros.json is reported: " + QString::fromUtf8(broken));
    }

    // Blank is empty, not broken.
    writeAll(path, "  \n");
    check(loadMacros(path).error.isEmpty(), "a blank macros.json is an empty one");
    QDir(profileDir("default")).removeRecursively();
}

// Wait up to MS for CONDITION, checking every 50 ms.
bool waitFor(const std::function<bool()> &condition, int ms) {
    QElapsedTimer t;
    t.start();
    while (!condition()) {
        if (t.elapsed() > ms)
            return false;
        QThread::msleep(50);
    }
    return true;
}

void testSeveralClients(const QString &scratch) {
    QString error;
    QDir(profilesRoot()).removeRecursively();
    check(createProfile("one", &error) && createProfile("two", &error), "two profiles: " + error);
    const QString one = profileDir("one");
    const QString two = profileDir("two");
    const qint64 me = QCoreApplication::applicationPid();

    // client.pid alone names nothing: not without the lock held by that process.
    check(!clientPid(one), "no pid file, no client");
    check(runningClients().isEmpty(), "nothing runs");
    writeAll(one + "/client.pid", QByteArray::number(me) + "\n");
    check(!clientPid(one), "a pid file whose process does not hold the lock names nothing");
    writeAll(one + "/client.pid", "not a pid\n");
    check(!clientPid(one), "a pid file that is not a number names nothing");

    // This process as the client: the lock held, and the pid published.
    writeAll(one + "/client.pid", QByteArray::number(me) + "\n");
    const QByteArray lockPath = QFile::encodeName(one + "/.lock");
    const int fd = ::open(lockPath.constData(), O_RDWR | O_CREAT | O_CLOEXEC, 0600);
    check(fd >= 0 && ::flock(fd, LOCK_EX | LOCK_NB) == 0, "the test holds one's lock");
    check(processHasOpen(me, one + "/.lock"), "this process has the lock file open");
    check(!processHasOpen(me, two + "/flags.json"), "and not a file it never opened");
    same(clientPid(one).value_or(-1), me, "the pid file names the lock's holder");
    QList<RunningClient> running = runningClients();
    check(running.size() == 1 && running[0].profile == "one" && running[0].pid == me,
          "one is listed as running, with its process");
    QString why;
    check(!startClient("one", QString(), &why) && why.contains("already open"),
          "a profile in use is not started again: " + why);
    ::close(fd);
    check(!clientPid(one) && runningClients().isEmpty(), "a released lock is no longer running");
    QFile::remove(one + "/client.pid");

    // Another process as the client: this program run as a stand-in that
    // holds two's lock and publishes its pid as the client does. Stop must
    // end exactly that process.
    QProcess holder;
    holder.setProgram(QCoreApplication::applicationFilePath());
    holder.setArguments({"--self-test-client", two});
    holder.start();
    check(holder.waitForStarted(5000), "the stand-in client starts");
    check(waitFor([&] { return clientPid(two).has_value(); }, 5000), "the other process is found as two's client");
    const qint64 child = clientPid(two).value_or(-1);
    same(child, holder.processId(), "by the pid it wrote");
    running = runningClients();
    check(running.size() == 1 && running[0].profile == "two" && running[0].pid == child, "two is listed as running");
    check(stopClient("two", &why), "stop two: " + why);
    check(holder.waitForFinished(5000), "stopping the client ends it");
    check(holder.exitStatus() == QProcess::CrashExit, "by SIGTERM");
    check(!profileInUse(two), "two's lock is free again");
    check(QFileInfo::exists(two + "/client.pid") && !clientPid(two),
          "the pid file the fake left behind names nothing");
    check(!stopClient("two", &why) && why.startsWith("No client runs"), "stopping it again is refused: " + why);
    check(!stopClient("../x", &why), "a path is not a profile to stop");

    // The launch command, per profile, through a fake launcher.
    const QString bin = scratch + "/bin";
    QDir().mkpath(bin);
    const QString launcher = bin + "/intoxicated";
    const QString record = scratch + "/launched";
    QDir().mkpath(record);
    writeAll(launcher, "#!/bin/sh\nprintf '%s|%s|%s\\n' \"$INTOXICATED_PROFILE\" \"$#\" \"$*\" > '" +
                           QFile::encodeName(record) + "/'\"$INTOXICATED_PROFILE\"\n");
    QFile::setPermissions(launcher, QFileDevice::ReadOwner | QFileDevice::WriteOwner | QFileDevice::ExeOwner);
    const QByteArray savedPath = qgetenv("PATH");
    qputenv("PATH", QFile::encodeName(bin) + ":" + savedPath);
    const LaunchCommand c = launchCommand("two", "189707");
    same(c.program, launcher, "the launcher on PATH is run");
    same(c.arguments, QStringList({"189707"}), "with the link as its one argument");
    same(c.environment.value("INTOXICATED_PROFILE"), QString("two"), "and INTOXICATED_PROFILE set");
    same(launchCommand("one", QString()).arguments, QStringList(), "no link, no argument");
    check(startClient("one", QString(), &why), "start one: " + why);
    check(startClient("two", "189707", &why), "start two: " + why);
    check(waitFor([&] { return QFileInfo::exists(record + "/one") && QFileInfo::exists(record + "/two"); }, 5000),
          "both launchers ran");
    same(readAll(record + "/one"), QByteArray("one|0|\n"), "one's launcher got its profile and no argument");
    same(readAll(record + "/two"), QByteArray("two|1|189707\n"), "two's launcher got its profile and the link");
    check(!startClient("../x", QString(), &why), "a path is not a profile to start");
    qputenv("PATH", savedPath);
    QDir(profilesRoot()).removeRecursively();
}

} // namespace

int runSelfTestClient(const QString &dir) {
    // What the client does with a profile, and nothing else: hold its lock
    // and publish this process's id, until a signal ends the process.
    const QByteArray lock = QFile::encodeName(dir + "/.lock");
    const int fd = ::open(lock.constData(), O_RDWR | O_CREAT | O_CLOEXEC, 0600);
    if (fd < 0 || ::flock(fd, LOCK_EX | LOCK_NB) != 0)
        return 3;
    writeAll(dir + "/client.pid", QByteArray::number(QCoreApplication::applicationPid()) + "\n");
    for (int i = 0; i < 600; ++i)
        QThread::msleep(100);
    return 0;
}

int runSelfTest() {
    QTemporaryDir scratch;
    if (!scratch.isValid()) {
        std::fprintf(stderr, "self-test: no scratch directory\n");
        return 1;
    }
    const QString root = QFileInfo(scratch.path()).canonicalFilePath();
    qputenv("XDG_CONFIG_HOME", QFile::encodeName(root + "/config"));
    qputenv("XDG_DATA_HOME", QFile::encodeName(root + "/data"));
    if (!settingsConfPath().startsWith(root + "/") || !profilesRoot().startsWith(root + "/")) {
        std::fprintf(stderr, "self-test: the paths are not in the scratch directory; refusing to run\n");
        return 1;
    }

    testPaths(root);
    testSettingsConf();
    testFlagRules();
    testFlagsFiles();
    testImport();
    testPresets();
    testQualityPresets();
    testProfileFiles();
    testVideoMemoryDefault();
    testProfiles();
    testSndstat();
    testSsrTable();
    testSsrValues();
    testSsrSettings();
    testSsrLauncher(root);
    testShaderTables();
    testEffectSettings();
    testShaderModes();
    testLensAndSharpen();
    testEffectsHotkey();
    testRayTracing();
    testShaderLauncher(root);
    testMacros();
    testSeveralClients(root);

    std::printf("self-test: %d checks, %d failed (scratch %s)\n", g_checks, g_failures, qPrintable(root));
    return g_failures == 0 ? 0 : 1;
}

} // namespace intox
