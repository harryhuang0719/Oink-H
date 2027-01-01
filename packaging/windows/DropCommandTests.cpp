#include "DropCommand.h"
#include "DropRegistration.h"
#include <cassert>
#include <vector>
#ifdef _WIN32
#include <windows.h>
#include <shellapi.h>
#endif

static void selection() {
    const std::wstring agent = LR"(C:\Program Files\Oink\oink-agent.exe)";
    const auto line = [&](const std::vector<std::wstring>& paths) {
        return drop_command::command_line(agent, paths.size(), [&](size_t index) -> std::wstring_view {
            return paths.at(index);
        });
    };
    const std::vector<std::wstring> mixed = {LR"(C:\foo bar\-file & %TEMP%.txt)", LR"(C:\)", LR"(\\server\share\资料)"};
    const auto args = line(mixed);
    // MSVC's assert stringifies its expression. Keep raw paths out of the
    // macro so its diagnostic string never reinterprets their backslashes.
    const std::wstring expected = LR"("C:\Program Files\Oink\oink-agent.exe" oink-drop -- "C:\foo bar\-file & %TEMP%.txt" "C:\\" "\\server\share\资料")";
    assert(args == expected);
#ifdef _WIN32
    int count = 0;
    auto argv = CommandLineToArgvW(args.c_str(), &count);
    assert(argv && count == 6 && argv[0] == agent);
    for (size_t i = 0; i < mixed.size(); ++i) assert(argv[3 + i] == mixed[i]);
    LocalFree(argv);
#endif
    assert(line({}).empty());
    assert(!line(std::vector<std::wstring>(64, mixed.front())).empty());
    assert(line(std::vector<std::wstring>(65, mixed.front())).empty());
    for (const auto* invalid : {L"", L"relative", L"C:relative", LR"(\rooted)", L"--help", LR"(C:\foo" --another)",
                                 LR"(\\.\pipe\name)", LR"(\\?\GLOBALROOT\Device\HarddiskVolume1)"}) {
        assert(line({mixed[0], invalid, mixed[2]}).empty());
    }
    std::wstring longest = LR"(C:\file)";
    longest.append(32766 - line({longest}).size(), L'x');
    assert(line({longest}).size() == 32766);
    assert(line({longest + L"x"}).empty());
    assert(line({longest, mixed.front()}).empty());
}

static void uninstall() {
    const std::wstring program = LR"(C:\Program Files\Oink)";
    for (const std::wstring prefix : {L"", L"Software\\Classes\\", L"mount_Classes\\"}) {
        const auto verb = prefix + L"AllFilesystemObjects\\shell\\" + own::dropVerb;
        const auto clsid = prefix + L"CLSID\\" + own::dropClass;
        for (const bool verb_owned : {false, true}) {
            for (const bool class_owned : {false, true}) {
                std::vector<std::wstring> removed;
                drop_registration::cleanup(prefix, program,
                    [&](const std::wstring& key, const std::wstring& name, const std::wstring& expected) {
                        if (key == verb + L"\\command" && name == L"DelegateExecute")
                            return verb_owned && expected == own::dropClass;
                        return class_owned && key == clsid + L"\\InprocServer32" && name.empty() &&
                            expected == program + L"\\OinkPasteMenu.dll";
                    }, [&](const std::wstring& key) { removed.push_back(key); });
                std::vector<std::wstring> expected;
                if (verb_owned) expected.push_back(verb);
                if (class_owned) expected.push_back(clsid);
                assert(removed == expected);
            }
        }
    }
}

int main() {
    selection();
    uninstall();
}
