#pragma once
#include "../../tools/oink-cleanup/inventory.h"
#include <string>

namespace drop_registration {
// Both uninstall paths inspect these same two product-private roots. Never
// remove AllFilesystemObjects, a shell parent or a replacement handler.
template<class Matches, class Remove>
void cleanup(const std::wstring& prefix, const std::wstring& program, Matches matches, Remove remove) {
    const auto verb = prefix + L"AllFilesystemObjects\\shell\\" + own::dropVerb;
    const auto clsid = prefix + L"CLSID\\" + own::dropClass;
    if (matches(verb + L"\\command", L"DelegateExecute", own::dropClass)) remove(verb);
    if (!program.empty() && matches(clsid + L"\\InprocServer32", L"", program + L"\\OinkPasteMenu.dll")) remove(clsid);
}
}
