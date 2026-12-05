/* Run via x11_test.sh, never against an existing desktop. */
#include "x11_input.h"

#include <math.h>
#include <stdio.h>
#include <string.h>
#include <X11/Xlib.h>
#include <X11/keysym.h>

static const long input_mask = KeyPressMask | KeyReleaseMask | ButtonPressMask |
    ButtonReleaseMask | PointerMotionMask;

static bool event_is(Display *display, Window target, int type, unsigned int code)
{
    XEvent event;
    while (XCheckWindowEvent(display, target, input_mask, &event)) {
        if (event.type == MotionNotify)
            continue;
        unsigned int actual = (event.type == KeyPress || event.type == KeyRelease) ?
            event.xkey.keycode : event.xbutton.button;
        if (!event.xany.send_event && event.type == type && actual == code)
            return true;
        fprintf(stderr, "Expected event %d/%u, got %d/%u\n", type, code, event.type, actual);
        return false;
    }
    fprintf(stderr, "Missing event %d/%u\n", type, code);
    return false;
}

static bool no_input(Display *display, Window target)
{
    XEvent event;
    while (XCheckWindowEvent(display, target, input_mask, &event))
        if (event.type != MotionNotify)
            return false;
    return true;
}

static bool physical_key_down(Display *display, KeyCode code)
{
    char keys[32];
    XQueryKeymap(display, keys);
    return ((unsigned char)keys[code / 8] & (1u << (code % 8))) != 0;
}

#define CHECK(condition) do { \
    if (!(condition)) { \
        fprintf(stderr, "Fixture check failed at line %d: %s\n", __LINE__, #condition); \
        goto done; \
    } \
} while (0)

int main(int argc, char **argv)
{
    if (argc == 2 && strcmp(argv[1], "--expect-unavailable") == 0) {
        if (!x11_input_init_threads())
            return 1;
        struct x11_input *unavailable = x11_input_open();
        if (!unavailable) {
            puts("X11 input refused to start without XAUTHORITY");
            return 0;
        }
        x11_input_close(unavailable);
        fputs("X11 input unexpectedly opened a display without XAUTHORITY\n", stderr);
        return 1;
    }
    if (argc != 1)
        return 1;
    int result = 1;
    Display *observer = NULL;
    struct x11_input *input = NULL;
    CHECK(x11_input_init_threads());
    input = x11_input_open();
    CHECK(input != NULL);
    observer = XOpenDisplay(NULL);
    CHECK(observer != NULL);
    XAutoRepeatOff(observer);  /* The fixture tests edges, not server repeat timing. */

    Window root = DefaultRootWindow(observer);
    Window target = XCreateSimpleWindow(observer, root, 10, 10, 160, 120, 0, 0, 0);
    XSelectInput(observer, target, input_mask);
    XMapWindow(observer, target);
    XSetInputFocus(observer, target, RevertToParent, CurrentTime);
    XSync(observer, True);

    int x, y;
    CHECK(!x11_input_absolute(input, NAN, 30));
    CHECK(x11_input_absolute(input, 50, 60));
    CHECK(x11_input_relative(input, 9, -7));
    CHECK(x11_input_location(input, &x, &y) && x == 59 && y == 53);

    KeyCode f8 = XKeysymToKeycode(observer, XK_F8);
    KeyCode shift = XKeysymToKeycode(observer, XK_Shift_L);
    CHECK(f8 && shift);
    CHECK(!x11_input_key(input, 0x100, false));
    CHECK(!x11_input_key(input, 0xff, false));
    CHECK(x11_input_key(input, 0x77, false));
    CHECK(x11_input_key(input, 0x77, false));
    CHECK(x11_input_key(input, 0x77, true));
    CHECK(x11_input_key(input, 0x77, true));
    CHECK(!x11_input_button(input, 6, false));
    CHECK(x11_input_button(input, 3, false));
    CHECK(x11_input_button(input, 3, true));
    CHECK(x11_input_scroll(input, 60, false));
    CHECK(x11_input_scroll(input, 60, true));
    CHECK(x11_input_location(input, &x, &y));  /* Drain adapter requests before checking observer. */
    XSync(observer, False);
    CHECK(event_is(observer, target, KeyPress, f8));
    CHECK(event_is(observer, target, KeyRelease, f8));
    CHECK(event_is(observer, target, ButtonPress, Button3));
    CHECK(event_is(observer, target, ButtonRelease, Button3));
    CHECK(no_input(observer, target));

    CHECK(x11_input_scroll(input, 60, false));
    CHECK(x11_input_scroll(input, -180, true));
    CHECK(x11_input_key(input, 0xa0, false));
    CHECK(x11_input_key(input, 0x10, false));
    CHECK(x11_input_key(input, 0x10, true));
    CHECK(x11_input_button(input, 5, false));
    CHECK(x11_input_location(input, &x, &y));
    XSync(observer, False);
    CHECK(event_is(observer, target, ButtonPress, 4));
    CHECK(event_is(observer, target, ButtonRelease, 4));
    CHECK(event_is(observer, target, ButtonPress, 6));
    CHECK(event_is(observer, target, ButtonRelease, 6));
    CHECK(event_is(observer, target, KeyPress, shift));
    CHECK(event_is(observer, target, ButtonPress, 9));
    CHECK(physical_key_down(observer, shift));
    CHECK(no_input(observer, target));

    CHECK(x11_input_scroll(input, 119, false));
    x11_input_release_all(input);  /* Same path as a stream disconnect. */
    x11_input_release_all(input);
    XSync(observer, False);
    CHECK(event_is(observer, target, KeyRelease, shift));
    CHECK(event_is(observer, target, ButtonRelease, 9));
    CHECK(!physical_key_down(observer, shift));
    CHECK(no_input(observer, target));

    CHECK(x11_input_scroll(input, 1, false));  /* No remainder from previous stream. */
    CHECK(x11_input_key(input, 0x77, false));
    CHECK(x11_input_button(input, 1, false));
    x11_input_close(input);
    input = NULL;
    XSync(observer, False);
    CHECK(event_is(observer, target, KeyPress, f8));
    CHECK(event_is(observer, target, ButtonPress, Button1));
    CHECK(event_is(observer, target, KeyRelease, f8));
    CHECK(event_is(observer, target, ButtonRelease, Button1));
    CHECK(!physical_key_down(observer, f8));
    CHECK(no_input(observer, target));
    puts("Xvfb fixture passed: motion, keys, buttons, wheel, disconnect and destruction");
    result = 0;

done:
    x11_input_close(input);
    if (observer)
        XCloseDisplay(observer);
    return result;
}
