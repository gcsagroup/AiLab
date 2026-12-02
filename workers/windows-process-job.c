// Windows x64 Node-API addon, loaded once by the Electron main process.
// Rebuild the bundled .node with MinGW and the Node v22.15.0 include/node headers:
// x86_64-w64-mingw32-gcc -std=c11 -Os -shared -s -Wl,--no-insert-timestamp -I<node-headers> workers/windows-process-job.c -o apps/windows-ui/windows-process-job.node
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <node_api.h>

static HANDLE owner_job;

static DWORD bind_process_tree(void) {
    if (owner_job) return ERROR_SUCCESS;
    HANDLE job = CreateJobObjectW(NULL, NULL); // unnamed, non-inheritable handle
    if (!job) return GetLastError();

    JOBOBJECT_EXTENDED_LIMIT_INFORMATION limits = {0};
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if (!SetInformationJobObject(job, JobObjectExtendedLimitInformation, &limits, sizeof(limits)) ||
        !AssignProcessToJobObject(job, GetCurrentProcess())) {
        DWORD error = GetLastError();
        CloseHandle(job);
        return error;
    }

    // Membership is inherited at process creation; ownership of this handle is not.
    // Windows must close it at process death, including a crash or TerminateProcess.
    owner_job = job;
    return ERROR_SUCCESS;
}

NAPI_MODULE_INIT() {
    // Electron is shipped under a product-specific exe name. Resolve its stable
    // Node-API export in the host instead of linking to a hard-coded node.exe.
    typedef napi_status (NAPI_CDECL *create_uint32_fn)(napi_env, uint32_t, napi_value *);
    create_uint32_fn create_uint32 = (create_uint32_fn)GetProcAddress(GetModuleHandleW(NULL), "napi_create_uint32");
    napi_value result;
    if (!create_uint32 || create_uint32(env, bind_process_tree(), &result) != napi_ok) return exports;
    return result;
}
