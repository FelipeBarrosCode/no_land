#include "x11_input.h"

#include <math.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <unistd.h>
#include <X11/Xlib.h>
#include <X11/keysym.h>
#include <X11/extensions/XTest.h>

struct x11_input {
    Display *display;
    KeyCode held_vk[256];
    unsigned int key_refs[256];
    bool held_button[10];
    int button_count;
    int wheel_remainder[2];
};

static bool local_display(const char *name)
{
    if (!name || *name++ != ':' || *name < '0' || *name > '9')
        return false;
    while (*name >= '0' && *name <= '9')
        ++name;
    return !*name || (name[0] == '.' && name[1] == '0' && !name[2]);
}

bool x11_input_init_threads(void)
{
    return XInitThreads() != 0;
}

struct x11_input *x11_input_open(void)
{
    const char *name = getenv("DISPLAY");
    const char *auth = getenv("XAUTHORITY");
    struct stat auth_stat;
    if (!local_display(name) || !auth || !*auth || stat(auth, &auth_stat) ||
        !S_ISREG(auth_stat.st_mode) || auth_stat.st_size == 0 || access(auth, R_OK))
        return NULL;
    struct x11_input *input = calloc(1, sizeof(*input));
    if (!input)
        return NULL;
    input->display = XOpenDisplay(name);
    int event, error, major, minor;
    if (!input->display || ScreenCount(input->display) != 1 ||
        !XTestQueryExtension(input->display, &event, &error, &major, &minor) ||
        major < 2 || (major == 2 && minor < 2)) {
        x11_input_close(input);
        return NULL;
    }
    unsigned char mapping[256];
    input->button_count = XGetPointerMapping(input->display, mapping, sizeof(mapping));
    if (input->button_count < 5) {
        x11_input_close(input);
        return NULL;
    }
    return input;
}

static KeySym keysym_for_vk(uint16_t vk)
{
    if (vk >= 0x30 && vk <= 0x39)
        return XK_0 + (vk - 0x30);
    if (vk >= 0x41 && vk <= 0x5a)
        return XK_a + (vk - 0x41);
    if (vk >= 0x60 && vk <= 0x69)
        return XK_KP_0 + (vk - 0x60);
    if (vk >= 0x70 && vk <= 0x87)
        return XK_F1 + (vk - 0x70);
    static const KeySym special[256] = {
        [0x08] = XK_BackSpace, [0x09] = XK_Tab, [0x0c] = XK_Clear,
        [0x0d] = XK_Return, [0x10] = XK_Shift_L, [0x11] = XK_Control_L,
        [0x12] = XK_Alt_L, [0x13] = XK_Pause, [0x14] = XK_Caps_Lock,
        [0x1b] = XK_Escape, [0x20] = XK_space, [0x21] = XK_Page_Up,
        [0x22] = XK_Page_Down, [0x23] = XK_End, [0x24] = XK_Home,
        [0x25] = XK_Left, [0x26] = XK_Up, [0x27] = XK_Right,
        [0x28] = XK_Down, [0x2c] = XK_Print, [0x2d] = XK_Insert,
        [0x2e] = XK_Delete, [0x5b] = XK_Super_L, [0x5c] = XK_Super_R,
        [0x5d] = XK_Menu, [0x6a] = XK_KP_Multiply, [0x6b] = XK_KP_Add,
        [0x6c] = XK_KP_Separator, [0x6d] = XK_KP_Subtract,
        [0x6e] = XK_KP_Decimal, [0x6f] = XK_KP_Divide,
        [0x90] = XK_Num_Lock, [0x91] = XK_Scroll_Lock,
        [0xa0] = XK_Shift_L, [0xa1] = XK_Shift_R,
        [0xa2] = XK_Control_L, [0xa3] = XK_Control_R,
        [0xa4] = XK_Alt_L, [0xa5] = XK_Alt_R,
        [0xba] = XK_semicolon, [0xbb] = XK_equal, [0xbc] = XK_comma,
        [0xbd] = XK_minus, [0xbe] = XK_period, [0xbf] = XK_slash,
        [0xc0] = XK_grave, [0xdb] = XK_bracketleft, [0xdc] = XK_backslash,
        [0xdd] = XK_bracketright, [0xde] = XK_apostrophe, [0xe2] = XK_less,
    };
    return vk < 256 ? special[vk] : NoSymbol;
}

bool x11_input_key(struct x11_input *input, uint16_t vk, bool release)
{
    if (vk >= 256)
        return false;
    KeyCode code = input->held_vk[vk];
    if (release) {
        if (!code)
            return true;
        if (input->key_refs[code] == 1 &&
            !XTestFakeKeyEvent(input->display, code, False, CurrentTime))
            return false;
        --input->key_refs[code];
        input->held_vk[vk] = 0;
    } else {
        if (code)
            return true;  /* X server handles auto-repeat. */
        KeySym sym = keysym_for_vk(vk);
        if (sym == NoSymbol)
            return false;
        /* Refresh this connection's cached keymap before resolving new downs.
         * Ups use the exact code originally pressed, even across remaps. */
        XEvent event;
        while (XCheckTypedEvent(input->display, MappingNotify, &event))
            XRefreshKeyboardMapping(&event.xmapping);
        code = XKeysymToKeycode(input->display, sym);
        if (!code && vk == 0xa5)
            code = XKeysymToKeycode(input->display, XK_ISO_Level3_Shift);
        if (!code || (!input->key_refs[code] &&
                      !XTestFakeKeyEvent(input->display, code, True, CurrentTime)))
            return false;
        ++input->key_refs[code];
        input->held_vk[vk] = code;
    }
    XFlush(input->display);
    return true;
}

bool x11_input_button(struct x11_input *input, int button, bool release)
{
    static const unsigned int game_stream_to_x11[] = {0, 1, 2, 3, 8, 9};
    if (button <= 0 || button >= (int)(sizeof(game_stream_to_x11) / sizeof(*game_stream_to_x11)))
        return false;
    unsigned int code = game_stream_to_x11[button];
    if ((int)code > input->button_count)
        return false;
    if (input->held_button[code] == !release)
        return true;
    if (!XTestFakeButtonEvent(input->display, code, !release, CurrentTime))
        return false;
    input->held_button[code] = !release;
    XFlush(input->display);
    return true;
}

static int signed_coordinate(int value)
{
    return value < INT16_MIN ? INT16_MIN : value > INT16_MAX ? INT16_MAX : value;
}

bool x11_input_relative(struct x11_input *input, int dx, int dy)
{
    bool ok = XTestFakeRelativeMotionEvent(input->display, signed_coordinate(dx),
                                           signed_coordinate(dy), CurrentTime);
    XFlush(input->display);
    return ok;
}

bool x11_input_absolute(struct x11_input *input, float root_x, float root_y)
{
    if (!isfinite(root_x) || !isfinite(root_y))
        return false;
    /* XTEST coordinates are signed 16-bit. The server clips to its current root. */
    int x = (int)fminf(fmaxf(root_x, 0), INT16_MAX);
    int y = (int)fminf(fmaxf(root_y, 0), INT16_MAX);
    bool ok = XTestFakeMotionEvent(input->display, 0, x, y, CurrentTime);
    XFlush(input->display);
    return ok;
}

bool x11_input_scroll(struct x11_input *input, int distance, bool horizontal)
{
    /* Sunshine passes a signed GameStream delta in units of 120 per detent. */
    int sum = input->wheel_remainder[horizontal] + signed_coordinate(distance);
    int ticks = sum / 120;
    input->wheel_remainder[horizontal] = sum % 120;
    unsigned int button = horizontal ? (ticks > 0 ? 7 : 6) : (ticks > 0 ? 4 : 5);
    if ((int)button > input->button_count)
        return ticks == 0;
    for (int i = 0; i < abs(ticks); ++i) {
        if (!XTestFakeButtonEvent(input->display, button, True, CurrentTime))
            return false;
        input->held_button[button] = true;
        if (!XTestFakeButtonEvent(input->display, button, False, CurrentTime))
            return false;
        input->held_button[button] = false;
    }
    XFlush(input->display);
    return true;
}

bool x11_input_location(struct x11_input *input, int *x, int *y)
{
    Window root, child;
    int win_x, win_y;
    unsigned int mask;
    return XQueryPointer(input->display, DefaultRootWindow(input->display), &root, &child,
                         x, y, &win_x, &win_y, &mask);
}

void x11_input_release_all(struct x11_input *input)
{
    for (unsigned int code = 0; code < 256; ++code) {
        if (input->key_refs[code]) {
            XTestFakeKeyEvent(input->display, code, False, CurrentTime);
            input->key_refs[code] = 0;
        }
        input->held_vk[code] = 0;
    }
    for (unsigned int code = 1; code < sizeof(input->held_button) / sizeof(*input->held_button); ++code) {
        if (input->held_button[code]) {
            XTestFakeButtonEvent(input->display, code, False, CurrentTime);
            input->held_button[code] = false;
        }
    }
    input->wheel_remainder[0] = input->wheel_remainder[1] = 0;
    XSync(input->display, False);
}

void x11_input_close(struct x11_input *input)
{
    if (input) {
        if (input->display) {
            x11_input_release_all(input);
            XCloseDisplay(input->display);
        }
        free(input);
    }
}
