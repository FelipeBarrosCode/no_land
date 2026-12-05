/* Linux smoke fixture: use Xlib dynamically so only libc headers are required.
 * Reads/writes its private XDG save counter and displays a short-lived window.
 */
#define _POSIX_C_SOURCE 200809L
#include <dlfcn.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

typedef struct _XDisplay Display;
typedef unsigned long Window;

static void directory(const char *path) {
    if (mkdir(path, 0700) && errno != EEXIST) {
        perror(path);
        exit(1);
    }
}

int main(void) {
    const char *home = getenv("HOME");
    const char *data = getenv("XDG_DATA_HOME");
    if (!home || !data || strcmp(home, "/home/runtime")) {
        fputs("Unexpected runtime HOME/XDG bindings\n", stderr);
        return 1;
    }
    char image[65] = {0};
    FILE *identity = fopen("/etc/noland-runtime-complete", "r");
    if (!identity || fscanf(identity, "%64s", image) != 1 || strlen(image) != 64) {
        fputs("Not running in the private runtime image\n", stderr);
        return 1;
    }
    fclose(identity);
    char local[4096], share[4096], app[4096], save[4096];
    if (snprintf(local, sizeof(local), "%s/.local", home) >= (int)sizeof(local)
        || snprintf(share, sizeof(share), "%s/.local/share", home) >= (int)sizeof(share)
        || snprintf(app, sizeof(app), "%s/noland-storage-fixture", data) >= (int)sizeof(app)
        || snprintf(save, sizeof(save), "%s/counter.txt", app) >= (int)sizeof(save)) return 1;
    directory(local); directory(share); directory(app);
    int counter = 16;
    FILE *file = fopen(save, "r");
    if (file) {
        if (fscanf(file, "%d", &counter) != 1) return 1;
        fclose(file);
    }
    file = fopen(save, "w");
    if (!file) return 1;
    fprintf(file, "%d\n", ++counter);
    if (fflush(file) || fsync(fileno(file)) || fclose(file)) return 1;

    void *library = dlopen("libX11.so.6", RTLD_NOW);
    if (!library) { fputs(dlerror(), stderr); return 1; }
#define FN(name, type) type name = (type)dlsym(library, #name)
    typedef Display *(*Open)(const char *);
    typedef int (*Screen)(Display *);
    typedef Window (*Root)(Display *, int);
    typedef Window (*Create)(Display *, Window, int, int, unsigned int, unsigned int,
                             unsigned int, unsigned long, unsigned long);
    typedef int (*Name)(Display *, Window, const char *);
    typedef int (*Map)(Display *, Window);
    typedef int (*Flush)(Display *);
    typedef int (*Close)(Display *);
    FN(XOpenDisplay, Open); FN(XDefaultScreen, Screen); FN(XRootWindow, Root);
    FN(XCreateSimpleWindow, Create); FN(XStoreName, Name); FN(XMapWindow, Map);
    FN(XFlush, Flush); FN(XCloseDisplay, Close);
    if (!XOpenDisplay || !XDefaultScreen || !XRootWindow || !XCreateSimpleWindow
        || !XStoreName || !XMapWindow || !XFlush || !XCloseDisplay) return 1;
    Display *display = XOpenDisplay(NULL);
    if (!display) { fputs("Cannot open managed display\n", stderr); return 1; }
    Window window = XCreateSimpleWindow(display, XRootWindow(display, XDefaultScreen(display)),
                                        60, 60, 480, 180, 0, 0, 0x246345);
    char title[128];
    snprintf(title, sizeof(title), "No Land Runtime - storage fixture counter %d", counter);
    XStoreName(display, window, title);
    XMapWindow(display, window);
    XFlush(display);
    printf("{\"counter\":%d,\"window\":%lu,\"home\":\"/home/runtime\",\"display\":\"%s\",\"runtimeImage\":\"%s\"}\n",
           counter, window, getenv("DISPLAY"), image);
    fflush(stdout);
    struct timespec wait = {.tv_sec = 12, .tv_nsec = 0};
    nanosleep(&wait, NULL);
    XCloseDisplay(display);
    dlclose(library);
    return 0;
}
