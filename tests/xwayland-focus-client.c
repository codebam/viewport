// SPDX-License-Identifier: MIT
//
// Does an X11 window get the input focus?
//
// The compositor is a window manager for Xwayland's clients, and a window
// manager is the only thing that can tell the X server which window has the
// keyboard. Nothing else does it: an X client that maps a window and waits
// gets `PointerRoot` forever unless the WM calls `SetInputFocus`.
//
// `PointerRoot` is not obviously broken from the outside, which is why this
// test exists. Keystrokes still arrive — X sends them to whatever window the
// cursor is over — so typing works, clicking works, and only the things that
// ask "am I focused?" behave differently. A game is one of those: it captures
// the mouse on focus, so under `PointerRoot` it never captures, never asks for
// a pointer lock, and never looks around, while every other input works.
//
// Modes:
//   (no argument) / focus   one window maps and must be given the focus
//   activate                two windows map; the second asks to be activated
//                           with the EWMH _NET_ACTIVE_WINDOW ClientMessage and
//                           must become the X server's focus
//   modal                   one window asks for _NET_WM_STATE_MODAL with the
//                           EWMH ClientMessage and the state must be written
//                           back to the window; then removing it must clear it
//
// Exit 0 if the checks pass, 1 if they fail, 2 if the test could not run.
#include <X11/Xatom.h>
#include <X11/Xlib.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int wait_focus(Display *display, Window window, int attempts) {
    for (int attempt = 0; attempt < attempts; attempt++) {
        Window focus;
        int revert;
        XGetInputFocus(display, &focus, &revert);
        if (focus == window) {
            return 1;
        }
        usleep(100000);
    }
    return 0;
}

static Window make_window(Display *display, int x, int y, int w, int h) {
    int screen = DefaultScreen(display);
    Window window = XCreateSimpleWindow(display, RootWindow(display, screen), x, y, w, h, 0,
                                        BlackPixel(display, screen), WhitePixel(display, screen));
    XSelectInput(display, window, StructureNotifyMask | FocusChangeMask);
    return window;
}

static void map_and_wait(Display *display, Window window) {
    XMapWindow(display, window);
    XFlush(display);
    for (;;) {
        XEvent event;
        XNextEvent(display, &event);
        if (event.type == MapNotify && event.xmap.window == window) {
            break;
        }
    }
}

// The EWMH root-window ClientMessage shape: action (0 remove, 1 add, 2 toggle),
// two atoms, source indication, and the timestamp.
static void send_client_message(Display *display, Window root, Window window, Atom type,
                                long a, long b, long c, long d) {
    XEvent event;
    memset(&event, 0, sizeof(event));
    event.xclient.type = ClientMessage;
    event.xclient.window = window;
    event.xclient.message_type = type;
    event.xclient.format = 32;
    event.xclient.data.l[0] = a;
    event.xclient.data.l[1] = b;
    event.xclient.data.l[2] = c;
    event.xclient.data.l[3] = d;
    event.xclient.data.l[4] = 0;
    XSendEvent(display, root, False, SubstructureRedirectMask | SubstructureNotifyMask, &event);
    XFlush(display);
}

static int property_has_atom(Display *display, Window window, Atom property, Atom want) {
    Atom actual = None;
    int format = 0;
    unsigned long count = 0;
    unsigned long after = 0;
    unsigned char *data = NULL;
    if (XGetWindowProperty(display, window, property, 0, 64, False, XA_ATOM, &actual, &format,
                           &count, &after, &data) != Success) {
        return 0;
    }
    int found = 0;
    if (data != NULL && format == 32) {
        Atom *atoms = (Atom *)data;
        for (unsigned long i = 0; i < count; i++) {
            if (atoms[i] == want) {
                found = 1;
                break;
            }
        }
    }
    if (data != NULL) {
        XFree(data);
    }
    return found;
}

static int wait_property(Display *display, Window window, Atom property, Atom want, int present,
                         int attempts) {
    for (int attempt = 0; attempt < attempts; attempt++) {
        if (property_has_atom(display, window, property, want) == present) {
            return 1;
        }
        usleep(100000);
    }
    return 0;
}

static int check_activate(Display *display) {
    int screen = DefaultScreen(display);
    Window root = RootWindow(display, screen);
    Window first = make_window(display, 0, 0, 800, 600);
    map_and_wait(display, first);
    if (!wait_focus(display, first, 100)) {
        fprintf(stderr, "the first window never got the input focus\n");
        return 1;
    }

    Window second = make_window(display, 40, 40, 400, 300);
    map_and_wait(display, second);
    XFlush(display);
    // Let Xwayland associate the new window's wl_surface before asking to
    // activate it; a real toolkit has already painted and committed by the
    // time its window is interactive.
    usleep(500000);

    Atom active = XInternAtom(display, "_NET_ACTIVE_WINDOW", False);
    // source indication 1 (application), CurrentTime, no requestor window.
    send_client_message(display, root, second, active, 1, CurrentTime, 0, 0);

    if (!wait_focus(display, second, 100)) {
        Window focus;
        int revert;
        XGetInputFocus(display, &focus, &revert);
        fprintf(stderr, "the second window never got the focus after _NET_ACTIVE_WINDOW "
                        "(focus 0x%lx, wanted 0x%lx)\n",
                (unsigned long)focus, (unsigned long)second);
        return 1;
    }
    printf("activated: 0x%lx holds the focus\n", (unsigned long)second);
    return 0;
}

static int check_modal(Display *display) {
    int screen = DefaultScreen(display);
    Window root = RootWindow(display, screen);
    Window window = make_window(display, 0, 0, 800, 600);
    map_and_wait(display, window);
    if (!wait_focus(display, window, 100)) {
        fprintf(stderr, "the window never got the input focus\n");
        return 1;
    }

    Atom state = XInternAtom(display, "_NET_WM_STATE", False);
    Atom modal = XInternAtom(display, "_NET_WM_STATE_MODAL", False);
    // Add the modal state.
    send_client_message(display, root, window, state, 1, (long)modal, 0, 1);
    if (!wait_property(display, window, state, modal, 1, 50)) {
        fprintf(stderr, "_NET_WM_STATE_MODAL was never written back to the window\n");
        return 1;
    }
    printf("modal added\n");

    // Remove it again.
    send_client_message(display, root, window, state, 0, (long)modal, 0, 1);
    if (!wait_property(display, window, state, modal, 0, 50)) {
        fprintf(stderr, "_NET_WM_STATE_MODAL was never cleared from the window\n");
        return 1;
    }
    printf("modal removed\n");
    return 0;
}

int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "focus";
    Display *display = XOpenDisplay(NULL);
    if (!display) {
        fprintf(stderr, "no X display — is Xwayland running?\n");
        return 2;
    }

    if (strcmp(mode, "activate") == 0) {
        return check_activate(display);
    }
    if (strcmp(mode, "modal") == 0) {
        return check_modal(display);
    }

    int screen = DefaultScreen(display);
    Window window = make_window(display, 0, 0, 800, 600);
    map_and_wait(display, window);

    // Polled rather than waited on: focus is set by the compositor a moment
    // after the map (the shell focuses a new window once it has seen it), and
    // how long that takes is not something to hard-code.
    if (wait_focus(display, window, 80)) {
        printf("focus: the window (0x%lx)\n", (unsigned long)window);
        return 0;
    }

    Window focus;
    int revert;
    XGetInputFocus(display, &focus, &revert);
    printf("focus: %s (0x%lx), wanted the window (0x%lx)\n",
           focus == PointerRoot ? "PointerRoot" : focus == None ? "None" : "another window",
           (unsigned long)focus, (unsigned long)window);
    return 1;
}
