// SPDX-License-Identifier: MIT
//
// An X11 client that asks the window manager to move it on press, the way a
// toolkit's own title bar does under Xwayland.
//
// The window is mapped, painted, and left to serve events. On the left
// button's press it sends `_NET_WM_MOVERESIZE` (direction 8, Move) as an EWMH
// ClientMessage to the root window, carrying the pointer's root coordinates
// and button 1 — the exact request an X client makes instead of moving
// itself. The compositor is expected to start an interactive move, forward
// pointer motion as layout deltas, and end the drag on the release without
// wedging its pointer grab.
//
// Lines printed for the test:
//   mapped 0x<id>     window is up and painted
//   configure x=.. y=.. w=.. h=..   a ConfigureNotify arrived
//   enter / leave     pointer crossed the window
//   press             left button reached the client
//   move-requested    _NET_WM_MOVERESIZE went to the root window
//   release           left button was released
//
// Exit 2 if there is no display to map into.
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

static void paint(Display *d, Window win, int screen, int w, int h) {
	GC gc = XCreateGC(d, win, 0, NULL);
	XSetForeground(d, gc, WhitePixel(d, screen));
	XFillRectangle(d, win, gc, 0, 0, (unsigned)w, (unsigned)h);
	XFreeGC(d, gc);
	XFlush(d);
}

static void request_move(Display *d, Window win, Window root, int x_root,
			 int y_root) {
	XEvent event;
	memset(&event, 0, sizeof(event));
	event.xclient.type = ClientMessage;
	event.xclient.window = win;
	event.xclient.message_type = XInternAtom(d, "_NET_WM_MOVERESIZE", False);
	event.xclient.format = 32;
	// EWMH: root coordinates, direction 8 (_NET_WM_MOVERESIZE_MOVE),
	// button 1 (left), source indication 1 (application).
	event.xclient.data.l[0] = x_root;
	event.xclient.data.l[1] = y_root;
	event.xclient.data.l[2] = 8;
	event.xclient.data.l[3] = 1;
	event.xclient.data.l[4] = 1;
	XSendEvent(d, root, False,
		   SubstructureRedirectMask | SubstructureNotifyMask, &event);
	XFlush(d);
}

int main(void) {
	const int w = 400, h = 300;
	Display *d = XOpenDisplay(NULL);
	if (!d) {
		fprintf(stderr, "no X display — is Xwayland running?\n");
		return 2;
	}
	int screen = DefaultScreen(d);
	Window root = RootWindow(d, screen);
	Window win = XCreateSimpleWindow(d, root, 0, 0, (unsigned)w,
					 (unsigned)h, 0, BlackPixel(d, screen),
					 WhitePixel(d, screen));

	XStoreName(d, win, "Xwayland Drag Client");
	XClassHint class_hint = { .res_name = "viewport-drag-test",
				  .res_class = "ViewportDrag" };
	XSetClassHint(d, win, &class_hint);
	XSelectInput(d, win, StructureNotifyMask | ExposureMask |
				    EnterWindowMask | LeaveWindowMask |
				    ButtonPressMask | ButtonReleaseMask);

	XMapWindow(d, win);
	XFlush(d);

	int mapped = 0;
	for (;;) {
		XEvent event;
		XNextEvent(d, &event);
		switch (event.type) {
		case MapNotify:
			if (!mapped) {
				mapped = 1;
				paint(d, win, screen, w, h);
				printf("mapped 0x%lx\n", (unsigned long)win);
				fflush(stdout);
			}
			break;
		case Expose:
			paint(d, win, screen, w, h);
			break;
		case ConfigureNotify:
			printf("configure x=%d y=%d w=%d h=%d\n",
			       event.xconfigure.x, event.xconfigure.y,
			       event.xconfigure.width, event.xconfigure.height);
			fflush(stdout);
			break;
		case EnterNotify:
			printf("enter\n");
			fflush(stdout);
			break;
		case LeaveNotify:
			printf("leave\n");
			fflush(stdout);
			break;
		case ButtonPress:
			if (event.xbutton.button == Button1) {
				printf("press\n");
				fflush(stdout);
				request_move(d, win, root, event.xbutton.x_root,
					     event.xbutton.y_root);
				printf("move-requested\n");
				fflush(stdout);
			}
			break;
		case ButtonRelease:
			if (event.xbutton.button == Button1) {
				printf("release\n");
				fflush(stdout);
			}
			break;
		default:
			break;
		}
	}
	return 0;
}
