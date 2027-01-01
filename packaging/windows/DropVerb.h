#pragma once
#include "DropCommand.h"
#include "identity.h"
#include "../../tools/oink-cleanup/inventory.h"
#include <wrl/client.h>
#include <memory>

extern "C" IMAGE_DOS_HEADER __ImageBase;

// A static DelegateExecute verb is only activated on invocation. Unlike a %1
// command it supplies one ordered IShellItemArray, even for mixed selections.
class DropVerb final : public IExecuteCommand, public IObjectWithSelection {
    LONG refs = 1;
    Microsoft::WRL::ComPtr<IShellItemArray> selection;
    bool quiet = false;

    HRESULT launch() {
        const auto items = selection;
        if (!items) return E_INVALIDARG;
        DWORD count = 0;
        HRESULT status = items->GetCount(&count);
        if (FAILED(status)) return status;

        // Resolve only the packaged sibling. Neither the selection, the
        // caller's parameters, PATH nor the working directory chooses an exe.
        std::wstring folder(32768, L'\0');
        const DWORD size = GetModuleFileNameW(reinterpret_cast<HMODULE>(&__ImageBase), folder.data(),
                                             static_cast<DWORD>(folder.size()));
        if (!size || size >= folder.size()) return HRESULT_FROM_WIN32(ERROR_BAD_PATHNAME);
        folder.resize(size);
        const auto slash = folder.find_last_of(L'\\');
        if (slash == folder.npos) return HRESULT_FROM_WIN32(ERROR_BAD_PATHNAME);
        folder.resize(slash);
        const auto agent = folder + L"\\" ID_AGENT;
        std::unique_ptr<wchar_t, decltype(&CoTaskMemFree)> path(nullptr, CoTaskMemFree);
        auto command = drop_command::command_line(agent, count, [&](size_t index) -> std::wstring_view {
            Microsoft::WRL::ComPtr<IShellItem> item;
            if (FAILED(items->GetItemAt(static_cast<DWORD>(index), item.GetAddressOf()))) return {};
            PWSTR value = nullptr;
            if (FAILED(item->GetDisplayName(SIGDN_FILESYSPATH, &value)) || !value) return {};
            path.reset(value);
            if (!WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, value, -1, nullptr, 0, nullptr, nullptr)) return {};
            return value;
        });
        if (command.empty()) return E_INVALIDARG;
        STARTUPINFOW startup{};
        startup.cb = sizeof(startup);
        PROCESS_INFORMATION process{};
        if (!CreateProcessW(agent.c_str(), command.data(), nullptr, nullptr, FALSE, CREATE_NO_WINDOW,
                            nullptr, folder.c_str(), &startup, &process)) return HRESULT_FROM_WIN32(GetLastError());
        CloseHandle(process.hThread);
        CloseHandle(process.hProcess);
        return S_OK;
    }

public:
    DropVerb() { InterlockedIncrement(&objects); }
    ~DropVerb() { InterlockedDecrement(&objects); }
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID iid, void** out) override {
        if (!out) return E_POINTER;
        *out = nullptr;
        if (iid == IID_IUnknown || iid == IID_IExecuteCommand) *out = static_cast<IExecuteCommand*>(this);
        else if (iid == IID_IObjectWithSelection) *out = static_cast<IObjectWithSelection*>(this);
        else return E_NOINTERFACE;
        AddRef();
        return S_OK;
    }
    ULONG STDMETHODCALLTYPE AddRef() override { return InterlockedIncrement(&refs); }
    ULONG STDMETHODCALLTYPE Release() override { ULONG n = InterlockedDecrement(&refs); if (!n) delete this; return n; }
    HRESULT STDMETHODCALLTYPE SetSelection(IShellItemArray* items) override { selection = items; return S_OK; }
    HRESULT STDMETHODCALLTYPE GetSelection(REFIID iid, void** out) override {
        if (!out) return E_POINTER;
        *out = nullptr;
        return selection ? selection->QueryInterface(iid, out) : E_FAIL;
    }
    HRESULT STDMETHODCALLTYPE SetKeyState(DWORD) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE SetParameters(LPCWSTR) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE SetPosition(POINT) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE SetShowWindow(int) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE SetNoShowUI(BOOL value) override { quiet = value != FALSE; return S_OK; }
    HRESULT STDMETHODCALLTYPE SetDirectory(LPCWSTR) override { return S_OK; }
    HRESULT STDMETHODCALLTYPE Execute() override {
        try {
            const auto status = launch();
            if (FAILED(status) && !quiet) {
                MessageBoxW(nullptr, L"Could not add this selection. Choose up to 64 files or folders, "
                    L"or use the Oink Drop window for long paths.", L"Oink Drop", MB_OK | MB_ICONWARNING);
            }
            return status;
        } catch (const std::bad_alloc&) {
            return E_OUTOFMEMORY;
        }
    }
};
