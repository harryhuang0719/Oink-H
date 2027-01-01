#pragma once
#include <string>
#include <string_view>

namespace drop_command {
// No command interpreter or environment-variable expansion. An Explorer verb
// receives the entire selection, not a series of unrelated single-file calls.
inline bool absolute(std::wstring_view path) {
    if (path.size() < 3 || path.find_first_of(L"\"\r\n") != path.npos || path.find(L'\0') != path.npos) return false;
    const bool extended = path.substr(0, 4) == L"\\\\?\\";
    if (extended) path.remove_prefix(4);
    if (path.size() < 3) return false;
    const auto c = path.front();
    if (((c >= L'A' && c <= L'Z') || (c >= L'a' && c <= L'z')) && path[1] == L':' && path[2] == L'\\') return true;
    if (extended) {
        if (path.substr(0, 4) != L"UNC\\") return false;
        path.remove_prefix(4);
    } else {
        if (path.substr(0, 2) != L"\\\\") return false;
        path.remove_prefix(2);
    }
    const auto slash = path.find(L'\\');
    return slash != path.npos && slash && path.substr(0, slash) != L"." &&
        slash + 1 < path.size() && path[slash + 1] != L'\\';
}

// An empty result rejects the whole selection. The UTF-16 CreateProcessW
// limit (including NUL) is lower than the broker's aggregate path budget.
template<class PathAt>
std::wstring command_line(const std::wstring& agent, size_t count, PathAt path_at) {
    if (!count || count > 64 || !absolute(agent)) return {};
    std::wstring line = L"\"" + agent + L"\" oink-drop --";
    for (size_t i = 0; i < count; ++i) {
        const std::wstring_view path = path_at(i);
        if (!absolute(path)) return {};
        // Double the backslashes preceding the closing quote (drive roots).
        // Otherwise the quote becomes literal and swallows the next argument.
        const auto trailing = path.size() - path.find_last_not_of(L'\\') - 1;
        if (line.size() + path.size() + trailing + 3 >= 32767) return {};
        line.append(L" \"").append(path).append(trailing, L'\\').push_back(L'"');
    }
    return line;
}
}
