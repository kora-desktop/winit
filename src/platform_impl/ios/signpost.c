// Marks in the system trace on iOS, next to iced's in Instruments' Points of Interest track.
// The signpost macros need literal names and formats, so they live in C.
#include <os/signpost.h>
#include <pthread.h>
#include <stdbool.h>

static os_log_t winit_log;
static pthread_once_t winit_once = PTHREAD_ONCE_INIT;

static void winit_log_create(void) {
    winit_log = os_log_create("rs.winit", OS_LOG_CATEGORY_POINTS_OF_INTEREST);
}

static os_log_t winit_signpost_log(void) {
    pthread_once(&winit_once, winit_log_create);
    return winit_log;
}

bool winit_signpost_enabled(void) {
    return os_signpost_enabled(winit_signpost_log());
}

void winit_signpost_event(const char *name) {
    os_log_t log = winit_signpost_log();
    if (!os_signpost_enabled(log)) {
        return;
    }
    os_signpost_event_emit(log, OS_SIGNPOST_ID_EXCLUSIVE, "winit", "%{public}s", name);
}
