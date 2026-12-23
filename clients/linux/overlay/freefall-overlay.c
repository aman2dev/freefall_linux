/*
 * freefall-overlay: a tiny click-through drawing layer for the Linux client.
 *
 * It creates two override-redirect ARGB windows on X11/XWayland:
 *   - a compact HUD (Freefall logo, state pill, activity log, spoken bubble)
 *     in the top-right corner of the screen;
 *   - an animated Freefall "Drop" cursor that flies to commanded points, with
 *     state glyphs, mic rings, a landing ripple and a small state pill.
 *
 * Both windows have an empty input shape, so every click passes through to
 * the app underneath and the overlay never steals focus. The parent
 * (freefall-linux) writes tab-separated commands on stdin and closes the pipe
 * on exit; the overlay exits with it.
 *
 * Commands (tab separated):
 *   state     <state> <label> [detail]
 *   log       <kind> <text>
 *   say       <text>
 *   cursor    <x> <y> <ripple 0|1>
 *   rest
 *   recording <0|1>
 *   mic       <0..1>
 *   live      <0|1> <provider> [error]
 *   transcript <user|agent> <final 0|1> <text>
 *   activity  <user|agent> <active 0|1> <interrupted 0|1>
 *   quit
 *
 * Both windows are drawn into offscreen cairo image surfaces and blitted in
 * one shot, and are mapped only after the first complete frame is ready, so
 * opening the overlay never flashes an empty or half-drawn window.
 *
 * Build deps: libx11, libxext (XShape), cairo, pangocairo.
 */

#define _GNU_SOURCE
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/shape.h>
#include <cairo/cairo.h>
#include <cairo/cairo-xlib.h>
#include <pango/pangocairo.h>

#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include "freefall_logo.h"

#ifndef M_PI
#define M_PI 3.14159265358979323846
#endif

/* ------------------------------------------------------------------ theme */

typedef struct { double r, g, b; } Rgb;

static const Rgb C_CANOPY_HI = { 1.000, 0.561, 0.380 };
static const Rgb C_CANOPY = { 1.000, 0.447, 0.275 };
static const Rgb C_CANOPY_DEEP = { 0.941, 0.345, 0.169 };
static const Rgb C_SKY = { 0.557, 0.749, 1.000 };
static const Rgb C_HOLD = { 1.000, 0.733, 0.180 };
static const Rgb C_HOLD_DEEP = { 0.910, 0.627, 0.063 };
static const Rgb C_CUTAWAY = { 1.000, 0.333, 0.467 };
static const Rgb C_LANDED = { 0.220, 0.788, 0.545 };
static const Rgb C_INK = { 0.953, 0.957, 0.969 };
static const Rgb C_INK2 = { 0.643, 0.663, 0.710 };
static const Rgb C_PANEL = { 0.075, 0.082, 0.105 };

/* ------------------------------------------------------------------ state */

enum {
    ST_IDLE = 0,
    ST_LISTENING,
    ST_THINKING,
    ST_WORKING,
    ST_WAITING,
    ST_PAUSED,
    ST_ERROR,
    ST_DONE
};

static int parse_state(const char *s) {
    if (!strcmp(s, "listening")) return ST_LISTENING;
    if (!strcmp(s, "thinking")) return ST_THINKING;
    if (!strcmp(s, "working")) return ST_WORKING;
    if (!strcmp(s, "waiting")) return ST_WAITING;
    if (!strcmp(s, "paused")) return ST_PAUSED;
    if (!strcmp(s, "error")) return ST_ERROR;
    if (!strcmp(s, "done")) return ST_DONE;
    return ST_IDLE;
}

static const char *state_word(int st) {
    switch (st) {
        case ST_LISTENING: return "Listening";
        case ST_THINKING: return "Thinking";
        case ST_WORKING: return "Working";
        case ST_WAITING: return "Waiting for you";
        case ST_PAUSED: return "Paused";
        case ST_ERROR: return "Error";
        case ST_DONE: return "Done";
        default: return "";
    }
}

static Rgb state_dot(int st) {
    switch (st) {
        case ST_WAITING:
        case ST_PAUSED: return C_HOLD;
        case ST_ERROR: return C_CUTAWAY;
        case ST_DONE: return C_LANDED;
        case ST_THINKING:
        case ST_WORKING: return C_SKY;
        default: return C_CANOPY;
    }
}

static Rgb state_drop(int st, int idx) {
    if (st == ST_WAITING || st == ST_PAUSED) {
        const Rgb c[3] = { C_HOLD, C_HOLD, C_HOLD_DEEP };
        return c[idx];
    }
    if (st == ST_ERROR) return C_CUTAWAY;
    const Rgb c[3] = { C_CANOPY_HI, C_CANOPY, C_CANOPY_DEEP };
    return c[idx];
}

#define MAX_LOGS 6
#define MAX_TEXT 512

/* Fixed HUD geometry (root points). */
#define HUD_W 390
#define HUD_H 220
#define HUD_MARGIN 8
#define HUD_PANEL_X 8
#define HUD_PANEL_Y 8
#define HUD_PANEL_W 374
#define HUD_PANEL_H 204
#define HUD_PAD 14

/* Cursor window geometry: tip at its centre, room for trail/ripple/pill. */
#define CUR_SIZE 280
#define CUR_CENTER 140

typedef struct {
    char kind[16];
    char text[MAX_TEXT];
} LogEntry;

typedef struct {
    Display *dpy;
    int screen;
    Window root;
    int screen_w, screen_h;
    Visual *visual;
    int depth;
    Colormap cmap;

    Window hud_win;
    /* Offscreen frame, then the Xlib window surface we blit it onto. */
    cairo_surface_t *hud_surface;
    cairo_t *hud_cr;
    cairo_surface_t *hud_xsurface;
    cairo_t *hud_xcr;
    cairo_surface_t *logo;

    Window cur_win;
    cairo_surface_t *cur_surface;
    cairo_t *cur_cr;
    cairo_surface_t *cur_xsurface;
    cairo_t *cur_xcr;
    int cur_win_x, cur_win_y;
    int mapped;

    /* Live session and captions. */
    int live_on;
    char live_provider[128];
    char live_error[256];
    char transcript_role[16];
    char transcript_text[MAX_TEXT];
    int transcript_final;
    double transcript_at;
    double transcript_until;
    int user_speaking;
    int agent_speaking;

    int state;
    int base_state;
    char label[128];
    char base_label[128];
    char detail[256];
    double state_since;
    double state_over_until;
    int recording;
    double mic_raw, mic_level;

    LogEntry logs[MAX_LOGS];
    int log_count;
    int log_head;

    char say[MAX_TEXT];
    double say_start;
    double say_until;

    /* Cursor flight and trail. */
    double tip_x, tip_y;
    double display_x, display_y;
    double home_x, home_y;
    int flying;
    double flight_start, flight_dur;
    double fsx, fsy, ftx, fty, fcx, fcy;
    double tilt, scale;
    int pending_ripple;
    int ripple_live;
    double ripple_start;
    double ripple_x, ripple_y;

    double trail_t[36];
    double trail_x[36];
    double trail_y[36];
    int trail_count;
    int trail_head;
    double last_trail_sample;

    double last_frame;
    int dirty;
    double now;
    int quit;
} Overlay;

static double clock_now(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double)ts.tv_sec + (double)ts.tv_nsec / 1e9;
}

/* ------------------------------------------------------------------ drawing helpers */

static void set_color(cairo_t *cr, Rgb c, double a) {
    cairo_set_source_rgba(cr, c.r, c.g, c.b, a);
}

static void rounded_rect(cairo_t *cr, double x, double y, double w, double h, double r) {
    if (r > w / 2) r = w / 2;
    if (r > h / 2) r = h / 2;
    if (r < 0) r = 0;
    cairo_new_sub_path(cr);
    cairo_arc(cr, x + w - r, y + r, r, -M_PI / 2, 0);
    cairo_arc(cr, x + w - r, y + h - r, r, 0, M_PI / 2);
    cairo_arc(cr, x + r, y + h - r, r, M_PI / 2, M_PI);
    cairo_arc(cr, x + r, y + r, r, M_PI, 3 * M_PI / 2);
    cairo_close_path(cr);
}

static PangoLayout *make_layout(cairo_t *cr, const char *text, const char *font, int max_w,
                                PangoEllipsizeMode ellipsize, int wrap) {
    PangoLayout *layout = pango_cairo_create_layout(cr);
    PangoFontDescription *desc = pango_font_description_from_string(font);
    pango_layout_set_font_description(layout, desc);
    pango_font_description_free(desc);
    if (max_w > 0) {
        pango_layout_set_width(layout, max_w * PANGO_SCALE);
        pango_layout_set_ellipsize(layout, ellipsize);
    }
    if (wrap) pango_layout_set_wrap(layout, PANGO_WRAP_WORD_CHAR);
    pango_layout_set_text(layout, text, -1);
    return layout;
}

static void measure_text(cairo_t *cr, const char *text, const char *font, int max_w,
                         PangoEllipsizeMode ellipsize, int *w, int *h) {
    PangoLayout *layout = make_layout(cr, text, font, max_w, ellipsize, 0);
    pango_layout_get_pixel_size(layout, w, h);
    g_object_unref(layout);
}

static void draw_text(cairo_t *cr, const char *text, const char *font, double x, double y, int max_w,
                      PangoEllipsizeMode ellipsize, int wrap, Rgb color, double alpha) {
    PangoLayout *layout = make_layout(cr, text, font, max_w, ellipsize, wrap);
    set_color(cr, color, alpha);
    cairo_move_to(cr, x, y);
    pango_cairo_show_layout(cr, layout);
    g_object_unref(layout);
}

/* Freefall Drop path in its 28x28 base coordinates (tip at 3,3). */
static void drop_path(cairo_t *cr) {
    double a0 = atan2(7.34 - 16.0, 18.43 - 16.0);
    double a1 = atan2(18.43 - 16.0, 7.34 - 16.0);
    cairo_move_to(cr, 3.0, 3.0);
    cairo_line_to(cr, 18.43, 7.34);
    cairo_arc(cr, 16.0, 16.0, 9.0, a0, a1);
    cairo_close_path(cr);
}

/* ------------------------------------------------------------------ cursor geometry */

static double ease_in_out_cubic(double u) {
    return u < 0.5 ? 4 * u * u * u : 1 - pow(-2 * u + 2, 3) / 2;
}

static double clampd(double v, double lo, double hi) {
    return v < lo ? lo : (v > hi ? hi : v);
}

static void trail_push(Overlay *o, double t, double x, double y) {
    if (t - o->last_trail_sample < 0.028) return;
    o->last_trail_sample = t;
    int was_empty = o->trail_count == 0;
    o->trail_t[o->trail_head] = t;
    o->trail_x[o->trail_head] = x;
    o->trail_y[o->trail_head] = y;
    o->trail_head = (o->trail_head + 1) % 36;
    if (!was_empty || o->trail_count < 36) o->trail_count++;
    if (o->trail_count > 36) o->trail_count = 36;
}

static void start_flight(Overlay *o, double tx, double ty, int ripple, double now) {
    tx = clampd(tx, 24.0, o->screen_w - 24.0);
    ty = clampd(ty, 24.0, o->screen_h - 24.0);
    double sx = o->display_x, sy = o->display_y;
    double dx = tx - sx, dy = ty - sy;
    double dist = hypot(dx, dy);
    o->pending_ripple = ripple;
    if (dist < 1.5) {
        o->tip_x = tx;
        o->tip_y = ty;
        o->display_x = tx;
        o->display_y = ty;
        o->flying = 0;
        o->tilt = 0;
        o->scale = 1;
        if (ripple) {
            o->ripple_live = 1;
            o->ripple_start = now;
            o->ripple_x = tx;
            o->ripple_y = ty;
        }
        o->dirty = 1;
        return;
    }
    double nx = -dy / dist, ny = dx / dist;
    if (ny > 0 || (ny == 0 && nx > 0)) {
        nx = -nx;
        ny = -ny;
    }
    double lift = fmin(dist * 0.22, 110.0);
    o->flying = 1;
    o->flight_start = now;
    o->flight_dur = clampd(dist / 1250.0, 0.30, 0.85);
    o->fsx = sx;
    o->fsy = sy;
    o->ftx = tx;
    o->fty = ty;
    o->fcx = (sx + tx) / 2 + nx * lift;
    o->fcy = (sy + ty) / 2 + ny * lift;
    o->last_trail_sample = 0;
    o->trail_count = 0;
    o->trail_head = 0;
    o->dirty = 1;
}

/* Advance the cursor one frame. */
static void step_cursor(Overlay *o, double now) {
    double dt = o->last_frame > 0 ? clampd(now - o->last_frame, 0, 0.05) : 1.0 / 60.0;
    if (dt <= 0) dt = 1.0 / 60.0;

    /* Mic level smoothing: fast attack, gentle release. */
    double tau = o->mic_raw > o->mic_level ? 0.04 : 0.18;
    o->mic_level += (o->mic_raw - o->mic_level) * (1 - exp(-dt / tau));
    if (fabs(o->mic_level) < 0.0005) o->mic_level = 0;

    if (o->flying) {
        double u = clampd((now - o->flight_start) / o->flight_dur, 0, 1);
        double e = ease_in_out_cubic(u);
        double a = (1 - e) * (1 - e), b = 2 * (1 - e) * e, c = e * e;
        double px = a * o->fsx + b * o->fcx + c * o->ftx;
        double py = a * o->fsy + b * o->fcy + c * o->fty;
        double tx = 2 * (1 - e) * (o->fcx - o->fsx) + 2 * e * (o->ftx - o->fcx);
        double ty = 2 * (1 - e) * (o->fcy - o->fsy) + 2 * e * (o->fty - o->fcy);
        if (u < 1.0) trail_push(o, now, px, py);
        double angle = atan2(ty, tx) * 180.0 / M_PI + 135.0;
        while (angle > 180) angle -= 360;
        while (angle < -180) angle += 360;
        double w = sin(M_PI * u);
        o->tilt = clampd(angle * w, -35.0, 35.0);
        o->scale = 1.0 + 0.12 * w;
        o->display_x = px;
        o->display_y = py;
        o->tip_x = px;
        o->tip_y = py;
        if (u >= 1.0) {
            o->flying = 0;
            o->tip_x = o->ftx;
            o->tip_y = o->fty;
            o->display_x = o->ftx;
            o->display_y = o->fty;
            o->tilt = 0;
            o->scale = 1;
            if (o->pending_ripple) {
                o->ripple_live = 1;
                o->ripple_start = now;
                o->ripple_x = o->ftx;
                o->ripple_y = o->fty;
            }
            o->pending_ripple = 0;
        }
    } else {
        o->display_x = o->tip_x;
        o->display_y = o->tip_y;
        o->tilt = 0;
        o->scale = 1;
    }

    /* Expire trail samples. */
    while (o->trail_count > 0) {
        int oldest = (o->trail_head - o->trail_count + 36) % 36;
        if (now - o->trail_t[oldest] <= 0.26) break;
        o->trail_count--;
    }
    if (o->ripple_live && now - o->ripple_start > 0.68) o->ripple_live = 0;

    /* Auto-return after done/error. */
    if (o->state_over_until > 0 && now >= o->state_over_until) {
        o->state_over_until = 0;
        o->state = o->base_state;
        snprintf(o->label, sizeof(o->label), "%s", o->base_label);
        o->state_since = now;
        o->dirty = 1;
    }
    if (o->say_until > 0 && now >= o->say_until) {
        o->say_until = 0;
        o->say[0] = '\0';
        o->dirty = 1;
    }
    if (o->transcript_until > 0 && now >= o->transcript_until) {
        o->transcript_until = 0;
        o->transcript_text[0] = '\0';
        o->transcript_role[0] = '\0';
        o->dirty = 1;
    }
}

/* ------------------------------------------------------------------ cursor drawing */

/* Copy a finished offscreen frame onto its X11 window in one operation. */
static void blit_image(cairo_t *xcr, cairo_surface_t *img) {
    cairo_save(xcr);
    cairo_set_operator(xcr, CAIRO_OPERATOR_SOURCE);
    cairo_set_source_surface(xcr, img, 0, 0);
    cairo_paint(xcr);
    cairo_restore(xcr);
}

static void draw_cursor(Overlay *o, double now) {
    cairo_t *cr = o->cur_cr;
    cairo_surface_t *surf = o->cur_surface;
    cairo_save(cr);
    cairo_set_operator(cr, CAIRO_OPERATOR_SOURCE);
    cairo_set_source_rgba(cr, 0, 0, 0, 0);
    cairo_paint(cr);
    cairo_restore(cr);
    cairo_set_operator(cr, CAIRO_OPERATOR_OVER);

    double tip_x = o->tip_x, tip_y = o->tip_y;
    double local_tip_x = CUR_CENTER, local_tip_y = CUR_CENTER;

    /* Trail behind the Drop. */
    for (int i = 0; i < o->trail_count; i++) {
        int idx = (o->trail_head - 1 - i + 72) % 36;
        double age = now - o->trail_t[idx];
        if (age < 0 || age > 0.26) continue;
        double k = i / 11.0;
        if (k > 1) k = 1;
        double r = 4.8 - 3.6 * k;
        double alpha = 0.42 * (1 - age / 0.26) * (1 - 0.6 * k);
        double lx = local_tip_x + (o->trail_x[idx] - tip_x);
        double ly = local_tip_y + (o->trail_y[idx] - tip_y);
        cairo_arc(cr, lx, ly, r, 0, 2 * M_PI);
        set_color(cr, C_CANOPY, alpha);
        cairo_fill(cr);
    }

    /* Landing ripple. */
    if (o->ripple_live) {
        double k = clampd((now - o->ripple_start) / 0.68, 0, 1);
        double lx = local_tip_x + (o->ripple_x - tip_x);
        double ly = local_tip_y + (o->ripple_y - tip_y);
        cairo_set_line_width(cr, 2.2);
        cairo_arc(cr, lx, ly, 12 + 30 * k, 0, 2 * M_PI);
        set_color(cr, C_CANOPY, 0.75 * (1 - k));
        cairo_stroke(cr);
        if (k > 0.12) {
            double k2 = clampd((k - 0.12) / 0.88, 0, 1);
            cairo_arc(cr, lx, ly, 8 + 22 * k2, 0, 2 * M_PI);
            set_color(cr, C_CANOPY, 0.35 * (1 - k2));
            cairo_stroke(cr);
        }
    }

    /* Done burst. */
    if (o->state == ST_DONE) {
        double b = now - o->state_since;
        if (b >= 0 && b < 0.7) {
            double k = b / 0.7;
            double cx = local_tip_x + 19.5, cy = local_tip_y + 19.5;
            cairo_set_line_width(cr, 2.0);
            cairo_arc(cr, cx, cy, 16 + 26 * k, 0, 2 * M_PI);
            set_color(cr, C_LANDED, 0.55 * (1 - k));
            cairo_stroke(cr);
        }
    }

    /* Mic rings while recording or while Server VAD hears speech. */
    double breath = 0;
    if (!o->flying
        && (o->state == ST_LISTENING || o->state == ST_THINKING || o->state == ST_WORKING)
        && now - o->state_since > 2.0) {
        breath = (1 - cos(2 * M_PI * (now - o->state_since - 2.0) / 3.6)) / 2.0;
    }
    double base_s = 1.5 * o->scale * (1.0 + 0.035 * breath);
    double drop_cx = local_tip_x + 13.0 * base_s;
    double drop_cy = local_tip_y + 13.0 * base_s - 1.5 * breath;
    if (o->recording || o->user_speaking) {
        double lv = clampd(o->mic_level, 0, 1);
        double r1 = 21.0 + 2.0 * lv;
        cairo_set_line_width(cr, 1.7);
        cairo_arc(cr, drop_cx, drop_cy, r1, 0, 2 * M_PI);
        set_color(cr, C_CANOPY, 0.55);
        cairo_stroke(cr);
        double r2 = 27.0 + 7.0 * lv + 2.0 * sin(now * 4.0);
        cairo_set_line_width(cr, 1.2);
        cairo_arc(cr, drop_cx, drop_cy, r2, 0, 2 * M_PI);
        set_color(cr, C_CANOPY, 0.22);
        cairo_stroke(cr);
    }
    if (o->agent_speaking && !o->recording) {
        double pulse = 0.5 + 0.5 * sin(now * 5.0);
        cairo_set_line_width(cr, 1.4);
        cairo_arc(cr, drop_cx, drop_cy, 23.0 + 2.0 * pulse, 0, 2 * M_PI);
        set_color(cr, C_SKY, 0.35 + 0.20 * pulse);
        cairo_stroke(cr);
    }

    /* The Drop itself, in 28x28 base units. */
    double S = base_s;
    cairo_save(cr);
    cairo_translate(cr, local_tip_x, local_tip_y - 1.5 * breath);
    cairo_scale(cr, S, S);
    cairo_translate(cr, -3.0, -3.0);
    cairo_translate(cr, 16.0, 16.0);
    cairo_rotate(cr, o->tilt * M_PI / 180.0);
    cairo_translate(cr, -16.0, -16.0);

    /* Soft glow. */
    Rgb glow = state_dot(o->state);
    for (int i = 0; i < 3; i++) {
        cairo_arc(cr, 16, 16, 12.5 + i * 2.0, 0, 2 * M_PI);
        set_color(cr, glow, 0.10 - i * 0.025);
        cairo_fill(cr);
    }

    /* Gradient body. */
    cairo_pattern_t *pat = cairo_pattern_create_linear(7, 7, 25, 25);
    Rgb c0 = state_drop(o->state, 0), c1 = state_drop(o->state, 1), c2 = state_drop(o->state, 2);
    cairo_pattern_add_color_stop_rgba(pat, 0.0, c0.r, c0.g, c0.b, 0.96);
    cairo_pattern_add_color_stop_rgba(pat, 0.52, c1.r, c1.g, c1.b, 1.0);
    cairo_pattern_add_color_stop_rgba(pat, 1.0, c2.r, c2.g, c2.b, 1.0);
    drop_path(cr);
    cairo_set_source(cr, pat);
    cairo_fill_preserve(cr);
    cairo_pattern_destroy(pat);

    /* Thinking shimmer inside the drop. */
    if (o->state == ST_THINKING) {
        cairo_save(cr);
        cairo_new_path(cr);
        drop_path(cr);
        cairo_clip(cr);
        cairo_translate(cr, 16, 16);
        cairo_rotate(cr, 25 * M_PI / 180.0);
        double phase = fmod(now, 1.1) / 1.1;
        double bx = -24 + 48 * phase;
        cairo_pattern_t *sh = cairo_pattern_create_linear(bx - 8, 0, bx + 8, 0);
        cairo_pattern_add_color_stop_rgba(sh, 0.0, 1, 1, 1, 0);
        cairo_pattern_add_color_stop_rgba(sh, 0.45, 1, 1, 1, 0.55);
        cairo_pattern_add_color_stop_rgba(sh, 0.75, C_SKY.r, C_SKY.g, C_SKY.b, 0.35);
        cairo_pattern_add_color_stop_rgba(sh, 1.0, 1, 1, 1, 0);
        cairo_rectangle(cr, bx - 8, -28, 16, 56);
        cairo_set_source(cr, sh);
        cairo_fill(cr);
        cairo_pattern_destroy(sh);
        cairo_restore(cr);
    }

    /* Glint. */
    cairo_save(cr);
    cairo_translate(cr, 12.5, 12.5);
    cairo_rotate(cr, -45 * M_PI / 180.0);
    cairo_scale(cr, 1.0, 6.0 / 9.0);
    cairo_arc(cr, 0, 0, 4.3, 0, 2 * M_PI);
    cairo_restore(cr);
    cairo_set_source_rgba(cr, 1, 1, 1, 0.34);
    cairo_fill(cr);

    /* White rim. */
    cairo_new_path(cr);
    drop_path(cr);
    cairo_set_line_width(cr, 1.6);
    cairo_set_source_rgba(cr, 1, 1, 1, 0.95);
    cairo_stroke(cr);

    /* State glyph. */
    cairo_set_source_rgba(cr, 1, 1, 1, 0.96);
    if (o->state == ST_WAITING || o->state == ST_PAUSED) {
        rounded_rect(cr, 12.9, 12.5, 2.2, 7.0, 0.9);
        cairo_fill(cr);
        rounded_rect(cr, 16.9, 12.5, 2.2, 7.0, 0.9);
        cairo_fill(cr);
    } else if (o->state == ST_ERROR) {
        rounded_rect(cr, 14.9, 10.4, 2.2, 6.6, 1.0);
        cairo_fill(cr);
        cairo_arc(cr, 16.0, 19.9, 1.35, 0, 2 * M_PI);
        cairo_fill(cr);
    } else if (o->state == ST_DONE) {
        cairo_set_line_width(cr, 2.1);
        cairo_set_line_cap(cr, CAIRO_LINE_CAP_ROUND);
        cairo_set_line_join(cr, CAIRO_LINE_JOIN_ROUND);
        cairo_move_to(cr, 12.2, 16.2);
        cairo_line_to(cr, 14.9, 18.9);
        cairo_line_to(cr, 19.9, 13.3);
        cairo_stroke(cr);
    }
    cairo_restore(cr);

    /* Small state pill under the Drop. */
    if (o->label[0] != '\0' && o->state != ST_IDLE) {
        const char *font = "Noto Sans Bold 10.5";
        int tw = 0, th = 0;
        measure_text(cr, o->label, font, 150, PANGO_ELLIPSIZE_END, &tw, &th);
        double pill_w = tw + 28;
        double pill_h = 24;
        double px = local_tip_x - pill_w / 2;
        double py = local_tip_y + 48;
        rounded_rect(cr, px, py, pill_w, pill_h, pill_h / 2);
        cairo_set_source_rgba(cr, 0.075, 0.082, 0.105, 0.90);
        cairo_fill_preserve(cr);
        cairo_set_source_rgba(cr, 1, 1, 1, 0.15);
        cairo_set_line_width(cr, 1.0);
        cairo_stroke(cr);
        double da = (o->state == ST_LISTENING)
            ? 0.60 + 0.40 * (0.5 + 0.5 * cos(now * 2 * M_PI / 1.2))
            : 1.0;
        cairo_arc(cr, px + 12, py + pill_h / 2, 3.3, 0, 2 * M_PI);
        set_color(cr, state_dot(o->state), da);
        cairo_fill(cr);
        PangoLayout *layout = make_layout(cr, o->label, font, 150, PANGO_ELLIPSIZE_END, 0);
        int lw = 0, lh = 0;
        pango_layout_get_pixel_size(layout, &lw, &lh);
        set_color(cr, C_INK, 0.95);
        cairo_move_to(cr, px + 21, py + (pill_h - lh) / 2.0);
        pango_cairo_show_layout(cr, layout);
        g_object_unref(layout);
    }

    /* Move the cursor window so the tip stays at the global target. */
    int wx = (int)lround(o->tip_x) - CUR_CENTER;
    int wy = (int)lround(o->tip_y) - CUR_CENTER;
    if (wx != o->cur_win_x || wy != o->cur_win_y) {
        o->cur_win_x = wx;
        o->cur_win_y = wy;
        XMoveWindow(o->dpy, o->cur_win, wx, wy);
    }

    cairo_surface_flush(surf);
    blit_image(o->cur_xcr, o->cur_surface);
    cairo_surface_flush(o->cur_xsurface);
}

/* ------------------------------------------------------------------ HUD drawing */

static Rgb log_kind_color(const char *kind) {
    if (!strcmp(kind, "error")) return C_CUTAWAY;
    if (!strcmp(kind, "voice")) return C_SKY;
    if (!strcmp(kind, "user")) return C_SKY;
    if (!strcmp(kind, "action")) return C_CANOPY;
    if (!strcmp(kind, "say")) return C_CANOPY;
    return C_INK2;
}

static void draw_hud(Overlay *o, double now) {
    cairo_t *cr = o->hud_cr;
    cairo_surface_t *surf = o->hud_surface;

    cairo_save(cr);
    cairo_set_operator(cr, CAIRO_OPERATOR_SOURCE);
    cairo_set_source_rgba(cr, 0, 0, 0, 0);
    cairo_paint(cr);
    cairo_restore(cr);
    cairo_set_operator(cr, CAIRO_OPERATOR_OVER);

    /* Soft drop shadow. */
    for (int i = 7; i >= 1; i--) {
        rounded_rect(cr, HUD_PANEL_X - i * 0.5, HUD_PANEL_Y + 1 - i * 0.5,
                     HUD_PANEL_W + i, HUD_PANEL_H + i, 14 + i);
        cairo_set_source_rgba(cr, 0, 0, 0, 0.055);
        cairo_fill(cr);
    }

    /* Glass panel. */
    rounded_rect(cr, HUD_PANEL_X, HUD_PANEL_Y, HUD_PANEL_W, HUD_PANEL_H, 14);
    cairo_set_source_rgba(cr, C_PANEL.r, C_PANEL.g, C_PANEL.b, 0.92);
    cairo_fill_preserve(cr);
    cairo_set_source_rgba(cr, 1, 1, 1, o->state == ST_ERROR ? 0.28 : 0.14);
    cairo_set_line_width(cr, 1.0);
    cairo_stroke(cr);

    double left = HUD_PANEL_X + HUD_PAD;
    double right = HUD_PANEL_X + HUD_PANEL_W - HUD_PAD;

    /* Freefall wordmark logo. */
    if (o->logo) {
        cairo_set_source_surface(cr, o->logo, left, HUD_PANEL_Y + 11);
        cairo_paint(cr);
    }

    /* Status pill, right aligned in the header. */
    const char *state_label = o->label[0] ? o->label : state_word(o->state);
    if (!state_label || !state_label[0]) state_label = "Freefall";
    const char *pill_font = "Noto Sans Bold 11";
    int lw = 0, lh = 0;
    measure_text(cr, state_label, pill_font, 150, PANGO_ELLIPSIZE_END, &lw, &lh);
    double pill_w = lw + 31;
    double pill_h = 26;
    double pill_x = right - pill_w;
    double pill_y = HUD_PANEL_Y + 14;
    rounded_rect(cr, pill_x, pill_y, pill_w, pill_h, pill_h / 2);
    cairo_set_source_rgba(cr, 1, 1, 1, 0.075);
    cairo_fill_preserve(cr);
    cairo_set_source_rgba(cr, 1, 1, 1, 0.10);
    cairo_set_line_width(cr, 1.0);
    cairo_stroke(cr);

    double da = 1.0;
    if (o->state == ST_LISTENING || o->state == ST_THINKING || o->state == ST_WORKING) {
        da = 0.58 + 0.42 * (0.5 + 0.5 * cos(now * 2 * M_PI / 1.2));
    }
    cairo_arc(cr, pill_x + 12.5, pill_y + pill_h / 2, 3.7, 0, 2 * M_PI);
    set_color(cr, state_dot(o->state), da);
    cairo_fill(cr);
    {
        PangoLayout *layout = make_layout(cr, state_label, pill_font, 150, PANGO_ELLIPSIZE_END, 0);
        int tw = 0, th = 0;
        pango_layout_get_pixel_size(layout, &tw, &th);
        set_color(cr, C_INK, 0.95);
        cairo_move_to(cr, pill_x + 22, pill_y + (pill_h - th) / 2.0);
        pango_cairo_show_layout(cr, layout);
        g_object_unref(layout);
    }

    /* Separator. */
    cairo_set_source_rgba(cr, 1, 1, 1, 0.085);
    cairo_set_line_width(cr, 1.0);
    cairo_move_to(cr, left, HUD_PANEL_Y + 52.5);
    cairo_line_to(cr, right, HUD_PANEL_Y + 52.5);
    cairo_stroke(cr);

    double content_top = HUD_PANEL_Y + 61;
    double content_w = right - left;

    /* Spoken line / Live caption: a highlighted bubble at the top of the
     * content area. Brain `say` text wins if both are active. */
    int say_active = o->say[0] != '\0' && o->say_until > 0 && now < o->say_until;
    int transcript_active = o->transcript_text[0] != '\0' && o->transcript_until > 0
        && now >= o->transcript_at && now < o->transcript_until;
    int caption_active = say_active || transcript_active;
    if (caption_active) {
        char caption[MAX_TEXT + 40];
        double until;
        Rgb accent = C_CANOPY;
        if (say_active) {
            snprintf(caption, sizeof(caption), "%s", o->say);
            until = o->say_until;
        } else {
            int is_user = !strcmp(o->transcript_role, "user");
            snprintf(caption, sizeof(caption), "%s: %s", is_user ? "You" : "Freefall", o->transcript_text);
            if (is_user) accent = C_SKY;
            until = o->transcript_until;
        }
        double remain = until - now;
        double fade = remain < 0.45 ? clampd(remain / 0.45, 0, 1) : 1.0;
        double box_h = 50;
        rounded_rect(cr, left, content_top, content_w, box_h, 10);
        cairo_set_source_rgba(cr, accent.r, accent.g, accent.b, 0.14 * fade);
        cairo_fill_preserve(cr);
        cairo_set_source_rgba(cr, accent.r, accent.g, accent.b, 0.42 * fade);
        cairo_set_line_width(cr, 1.0);
        cairo_stroke(cr);
        /* Accent bar. */
        rounded_rect(cr, left + 9, content_top + 10, 2.5, box_h - 20, 1.25);
        set_color(cr, accent, 0.95 * fade);
        cairo_fill(cr);
        PangoLayout *layout = make_layout(cr, caption, "Noto Sans Medium 12", (int)content_w - 32,
                                          PANGO_ELLIPSIZE_END, 1);
        pango_layout_set_height(layout, -2); /* wrap to at most two lines */
        set_color(cr, C_INK, 0.96 * fade);
        cairo_move_to(cr, left + 19, content_top + 8);
        pango_cairo_show_layout(cr, layout);
        g_object_unref(layout);
    }

    /* Activity log: newest lines brighter, oldest fade. With a caption
     * bubble active the last two log lines stay underneath it; otherwise five. */
    int max_lines = caption_active ? 2 : 5;
    int count = o->log_count < max_lines ? o->log_count : max_lines;
    int first = o->log_count - count;
    double log_top = caption_active ? content_top + 58 : content_top;
    const char *log_font = "Noto Sans 11";
    for (int i = 0; i < count; i++) {
        int idx = (o->log_head - o->log_count + first + i) % MAX_LOGS;
        if (idx < 0) idx += MAX_LOGS;
        LogEntry *e = &o->logs[idx];
        double y = log_top + i * 19.0;
        double age_rank = (count - 1 - i) / 4.0; /* 0 newest, 1 oldest */
        double alpha = 0.96 - 0.55 * clampd(age_rank, 0, 1);
        Rgb kc = log_kind_color(e->kind);
        cairo_arc(cr, left + 3.5, y + 8.5, 2.6, 0, 2 * M_PI);
        set_color(cr, kc, (strcmp(e->kind, "info") == 0 ? 0.45 : 0.95) * alpha);
        cairo_fill(cr);
        Rgb tc = C_INK;
        if (!strcmp(e->kind, "error")) {
            tc = (Rgb){ 1.0, 0.68, 0.74 };
        } else if (!strcmp(e->kind, "info")) {
            tc = C_INK2;
        }
        draw_text(cr, e->text, log_font, left + 13, y, (int)content_w - 13, PANGO_ELLIPSIZE_END, 0, tc, alpha);
    }

    /* Footer shortcut hint. */
    char footer[256];
    if (o->live_on) {
        if (o->live_provider[0]) {
            snprintf(footer, sizeof(footer), "LIVE %s    Ctrl+Space talk    Ctrl+Alt+Esc stop",
                     o->live_provider);
        } else {
            snprintf(footer, sizeof(footer), "LIVE    Ctrl+Space talk    Ctrl+Alt+Esc stop");
        }
    } else {
        snprintf(footer, sizeof(footer), "Ctrl+Space talk    Ctrl+Alt+Esc stop");
    }
    draw_text(cr, footer, "Noto Sans 9.5", left,
              HUD_PANEL_Y + HUD_PANEL_H - 26, (int)content_w, PANGO_ELLIPSIZE_END, 0, C_INK2, 0.62);

    cairo_surface_flush(surf);
    blit_image(o->hud_xcr, o->hud_surface);
    cairo_surface_flush(o->hud_xsurface);
}

/* ------------------------------------------------------------------ input protocol */

static void clean_field(char *dst, size_t cap, const char *src) {
    if (!cap) return;
    if (!src) {
        dst[0] = '\0';
        return;
    }
    size_t n = strlen(src);
    if (n >= cap) n = cap - 1;
    memcpy(dst, src, n);
    dst[n] = '\0';
}

static void push_log(Overlay *o, const char *kind, const char *text) {
    if (!text || !text[0]) return;
    LogEntry *e = &o->logs[o->log_head];
    clean_field(e->kind, sizeof(e->kind), kind && kind[0] ? kind : "info");
    clean_field(e->text, sizeof(e->text), text);
    o->log_head = (o->log_head + 1) % MAX_LOGS;
    if (o->log_count < MAX_LOGS) o->log_count++;
    o->dirty = 1;
}

static void handle_command(Overlay *o, char *line, double now) {
    if (!line[0]) return;
    char *fields[4] = { line, NULL, NULL, NULL };
    int nf = 1;
    for (char *p = line; *p && nf < 4; p++) {
        if (*p == '\t') {
            *p = '\0';
            fields[nf++] = p + 1;
        }
    }
    const char *cmd = fields[0];
    if (!strcmp(cmd, "state")) {
        const char *st = nf > 1 ? fields[1] : "idle";
        const char *label = nf > 2 ? fields[2] : "";
        const char *detail = nf > 3 ? fields[3] : "";
        int state = parse_state(st);
        char shown[128];
        if (label[0]) {
            snprintf(shown, sizeof(shown), "%s", label);
        } else {
            snprintf(shown, sizeof(shown), "%s", state_word(state));
        }
        snprintf(o->detail, sizeof(o->detail), "%s", detail);
        if (state == ST_ERROR || state == ST_DONE) {
            /* Show Done/Error for a few seconds even if Listening follows. */
            o->state = state;
            snprintf(o->label, sizeof(o->label), "%s", shown);
            o->state_since = now;
            o->state_over_until = now + (state == ST_ERROR ? 4.5 : 4.0);
            o->base_state = ST_IDLE;
            snprintf(o->base_label, sizeof(o->base_label), "Freefall");
        } else {
            o->base_state = state;
            snprintf(o->base_label, sizeof(o->base_label), "%s", shown);
            if (!(o->state_over_until > 0 && now < o->state_over_until)) {
                o->state_over_until = 0;
                o->state = state;
                snprintf(o->label, sizeof(o->label), "%s", shown);
                o->state_since = now;
            }
        }
        o->dirty = 1;
    } else if (!strcmp(cmd, "log")) {
        push_log(o, nf > 1 ? fields[1] : "info", nf > 2 ? fields[2] : "");
    } else if (!strcmp(cmd, "say")) {
        const char *text = nf > 1 ? fields[1] : "";
        clean_field(o->say, sizeof(o->say), text);
        o->say_start = now;
        o->say_until = now + 3.4 + fmin(4.0, 0.035 * (double)strlen(o->say));
        o->dirty = 1;
    } else if (!strcmp(cmd, "cursor")) {
        double x = nf > 1 ? atof(fields[1]) : 0;
        double y = nf > 2 ? atof(fields[2]) : 0;
        int ripple = nf > 3 ? atoi(fields[3]) : 0;
        start_flight(o, x, y, ripple, now);
    } else if (!strcmp(cmd, "rest")) {
        o->ripple_live = 0;
        start_flight(o, o->home_x, o->home_y, 0, now);
    } else if (!strcmp(cmd, "recording")) {
        o->recording = nf > 1 ? atoi(fields[1]) : 0;
        if (!o->recording) o->mic_raw = 0;
        o->dirty = 1;
    } else if (!strcmp(cmd, "mic")) {
        double v = nf > 1 ? atof(fields[1]) : 0;
        o->mic_raw = clampd(v, 0, 1);
    } else if (!strcmp(cmd, "live")) {
        o->live_on = nf > 1 ? atoi(fields[1]) : 0;
        clean_field(o->live_provider, sizeof(o->live_provider), nf > 2 ? fields[2] : "");
        clean_field(o->live_error, sizeof(o->live_error), nf > 3 ? fields[3] : "");
        if (!o->live_on) {
            o->user_speaking = 0;
            o->agent_speaking = 0;
        }
        o->dirty = 1;
    } else if (!strcmp(cmd, "transcript")) {
        const char *role = nf > 1 && fields[1][0] ? fields[1] : "agent";
        int is_final = nf > 2 ? atoi(fields[2]) : 0;
        const char *text = nf > 3 ? fields[3] : "";
        clean_field(o->transcript_role, sizeof(o->transcript_role), role);
        clean_field(o->transcript_text, sizeof(o->transcript_text), text);
        o->transcript_final = is_final;
        o->transcript_at = now;
        double life = is_final
            ? (strcmp(role, "user") == 0 ? 4.5 : 6.5)
            : 12.0;
        o->transcript_until = now + life + fmin(3.0, 0.025 * (double)strlen(text));
        o->dirty = 1;
    } else if (!strcmp(cmd, "activity")) {
        const char *who = nf > 1 ? fields[1] : "";
        int active = nf > 2 ? atoi(fields[2]) : 0;
        int interrupted = nf > 3 ? atoi(fields[3]) : 0;
        if (!strcmp(who, "user")) {
            o->user_speaking = active;
        } else if (!strcmp(who, "agent")) {
            o->agent_speaking = active && !interrupted;
        }
        if (interrupted) {
            o->agent_speaking = 0;
            o->transcript_text[0] = '\0';
            o->transcript_role[0] = '\0';
            o->transcript_until = 0;
        }
        o->dirty = 1;
    } else if (!strcmp(cmd, "quit")) {
        o->quit = 1;
    }
}

static char stdin_buf[1 << 16];
static size_t stdin_len = 0;

/* Read available complete lines from stdin. Returns 0 on EOF. */
static int read_stdin(Overlay *o, double now) {
    char tmp[4096];
    for (;;) {
        ssize_t n = read(STDIN_FILENO, tmp, sizeof(tmp));
        if (n > 0) {
            if (stdin_len + (size_t)n > sizeof(stdin_buf) - 1) stdin_len = 0;
            memcpy(stdin_buf + stdin_len, tmp, (size_t)n);
            stdin_len += (size_t)n;
            stdin_buf[stdin_len] = '\0';
            char *start = stdin_buf;
            for (;;) {
                char *nl = memchr(start, '\n', stdin_len - (size_t)(start - stdin_buf));
                if (!nl) break;
                *nl = '\0';
                size_t len = strlen(start);
                if (len && start[len - 1] == '\r') start[len - 1] = '\0';
                handle_command(o, start, now);
                start = nl + 1;
            }
            size_t used = (size_t)(start - stdin_buf);
            if (used > 0) {
                memmove(stdin_buf, start, stdin_len - used);
                stdin_len -= used;
                stdin_buf[stdin_len] = '\0';
            }
        } else if (n == 0) {
            return 0;
        } else {
            if (errno == EINTR) continue;
            if (errno == EAGAIN || errno == EWOULDBLOCK) return 1;
            return 0;
        }
    }
}

/* ------------------------------------------------------------------ X11 setup */

/* Open the X display, waiting for lazy-started XWayland after login/reboot.
 * On GNOME Wayland XWayland often starts on the first X11 connection and is
 * not ready yet when the client launches, so a one-shot XOpenDisplay fails
 * and the HUD/cursor would stay missing for the whole session. */
static Display *open_display_retry(double timeout_s) {
    const char *env = getenv("DISPLAY");
    char candidates[11][64];
    int n = 0;
    if (env && env[0]) {
        snprintf(candidates[n], sizeof(candidates[n]), "%s", env);
        n++;
    }
    for (int i = 0; i < 10 && n < 11; i++) {
        char cand[16];
        snprintf(cand, sizeof(cand), ":%d", i);
        if (env && env[0] && !strcmp(cand, env)) continue;
        snprintf(candidates[n], sizeof(candidates[n]), "%s", cand);
        n++;
    }
    double deadline = clock_now() + timeout_s;
    int announced = 0;
    for (;;) {
        for (int i = 0; i < n; i++) {
            Display *dpy = XOpenDisplay(candidates[i]);
            if (dpy) return dpy;
        }
        if (clock_now() >= deadline) break;
        if (!announced) {
            fprintf(stderr, "freefall-overlay: waiting for X display %s (XWayland may still be starting)...\n",
                    (env && env[0]) ? env : "(unset)");
            fflush(stderr);
            announced = 1;
        }
        usleep(150000);
    }
    fprintf(stderr, "freefall-overlay: cannot open X display %s; HUD and Drop cursor unavailable\n",
            (env && env[0]) ? env : "(unset)");
    return NULL;
}

static void set_atom_prop(Display *dpy, Window win, const char *name, const char *value) {
    Atom prop = XInternAtom(dpy, name, False);
    Atom val = XInternAtom(dpy, value, False);
    XChangeProperty(dpy, win, prop, XInternAtom(dpy, "ATOM", False), 32, PropModeReplace,
                    (unsigned char *)&val, 1);
}

static Window make_window(Overlay *o, int w, int h, int x, int y, const char *title) {
    XSetWindowAttributes swa;
    memset(&swa, 0, sizeof(swa));
    swa.colormap = o->cmap;
    swa.border_pixel = 0;
    swa.background_pixel = 0;
    swa.override_redirect = True;
    swa.event_mask = ExposureMask | StructureNotifyMask;
    Window win = XCreateWindow(o->dpy, o->root, x, y, (unsigned)w, (unsigned)h, 0, o->depth, InputOutput,
                               o->visual,
                               CWColormap | CWBorderPixel | CWBackPixel | CWOverrideRedirect | CWEventMask, &swa);
    XStoreName(o->dpy, win, title);
    set_atom_prop(o->dpy, win, "_NET_WM_WINDOW_TYPE", "_NET_WM_WINDOW_TYPE_OVERLAY");
    set_atom_prop(o->dpy, win, "_NET_WM_STATE", "_NET_WM_STATE_ABOVE");
    set_atom_prop(o->dpy, win, "_NET_WM_STATE", "_NET_WM_STATE_SKIP_TASKBAR");
    /* Empty input region: every click and key goes to the app underneath. */
    XShapeCombineRectangles(o->dpy, win, ShapeInput, 0, 0, NULL, 0, ShapeSet, Unsorted);
    return win;
}

static int overlay_init(Overlay *o) {
    memset(o, 0, sizeof(*o));
    o->dpy = open_display_retry(15.0);
    if (!o->dpy) return 0;
    o->screen = DefaultScreen(o->dpy);
    o->root = RootWindow(o->dpy, o->screen);
    o->screen_w = DisplayWidth(o->dpy, o->screen);
    o->screen_h = DisplayHeight(o->dpy, o->screen);

    XVisualInfo vinfo;
    if (!XMatchVisualInfo(o->dpy, o->screen, 32, TrueColor, &vinfo)) {
        fprintf(stderr, "freefall-overlay: no 32-bit ARGB visual\n");
        return 0;
    }
    o->visual = vinfo.visual;
    o->depth = vinfo.depth;
    o->cmap = XCreateColormap(o->dpy, o->root, o->visual, AllocNone);

    /* HUD in the top-right corner. */
    int hx = o->screen_w - HUD_W - 18;
    int hy = 46;
    if (hx < 8) hx = 8;
    if (hy + HUD_H > o->screen_h) hy = 18;
    o->hud_win = make_window(o, HUD_W, HUD_H, hx, hy, "Freefall HUD");
    o->hud_surface = cairo_image_surface_create(CAIRO_FORMAT_ARGB32, HUD_W, HUD_H);
    o->hud_cr = cairo_create(o->hud_surface);
    o->hud_xsurface = cairo_xlib_surface_create(o->dpy, o->hud_win, o->visual, HUD_W, HUD_H);
    o->hud_xcr = cairo_create(o->hud_xsurface);

    /* Embedded logo as a small ARGB image surface. */
    unsigned char *logo_pixels = malloc((size_t)FREEFALL_LOGO_W * FREEFALL_LOGO_H * 4);
    if (logo_pixels) {
        memcpy(logo_pixels, FREEFALL_LOGO_BGRA, (size_t)FREEFALL_LOGO_W * FREEFALL_LOGO_H * 4);
        o->logo = cairo_image_surface_create_for_data(logo_pixels, CAIRO_FORMAT_ARGB32,
                                                      FREEFALL_LOGO_W, FREEFALL_LOGO_H, FREEFALL_LOGO_W * 4);
    }

    /* Cursor window starts near the HUD so it is visible immediately. */
    o->tip_x = o->screen_w * 0.66;
    o->tip_y = o->screen_h * 0.30;
    if (o->tip_x < 180) o->tip_x = 180;
    if (o->tip_y < 150) o->tip_y = 150;
    o->display_x = o->tip_x;
    o->display_y = o->tip_y;
    o->home_x = o->tip_x;
    o->home_y = o->tip_y;
    o->cur_win_x = (int)lround(o->tip_x) - CUR_CENTER;
    o->cur_win_y = (int)lround(o->tip_y) - CUR_CENTER;
    o->cur_win = make_window(o, CUR_SIZE, CUR_SIZE, o->cur_win_x, o->cur_win_y, "Freefall cursor");
    o->cur_surface = cairo_image_surface_create(CAIRO_FORMAT_ARGB32, CUR_SIZE, CUR_SIZE);
    o->cur_cr = cairo_create(o->cur_surface);
    o->cur_xsurface = cairo_xlib_surface_create(o->dpy, o->cur_win, o->visual, CUR_SIZE, CUR_SIZE);
    o->cur_xcr = cairo_create(o->cur_xsurface);

    /* Defaults before the parent speaks. */
    o->state = ST_IDLE;
    o->base_state = ST_IDLE;
    snprintf(o->label, sizeof(o->label), "Freefall");
    snprintf(o->base_label, sizeof(o->base_label), "Freefall");
    double now = clock_now();
    o->state_since = now;
    o->last_frame = now;

    /* Render the first complete frame before mapping either window, then
     * map and present atomically: no blank or half-drawn flash on open. */
    step_cursor(o, now);
    draw_hud(o, now);
    draw_cursor(o, now);
    XMapRaised(o->dpy, o->hud_win);
    XMapRaised(o->dpy, o->cur_win);
    XRaiseWindow(o->dpy, o->cur_win);
    draw_hud(o, now);
    draw_cursor(o, now);
    XFlush(o->dpy);
    o->mapped = 1;
    o->dirty = 0;
    return 1;
}

static void overlay_shutdown(Overlay *o) {
    if (o->logo) cairo_surface_destroy(o->logo);
    if (o->hud_cr) cairo_destroy(o->hud_cr);
    if (o->hud_surface) cairo_surface_destroy(o->hud_surface);
    if (o->hud_xcr) cairo_destroy(o->hud_xcr);
    if (o->hud_xsurface) cairo_surface_destroy(o->hud_xsurface);
    if (o->cur_cr) cairo_destroy(o->cur_cr);
    if (o->cur_surface) cairo_surface_destroy(o->cur_surface);
    if (o->cur_xcr) cairo_destroy(o->cur_xcr);
    if (o->cur_xsurface) cairo_surface_destroy(o->cur_xsurface);
    if (o->hud_win) XDestroyWindow(o->dpy, o->hud_win);
    if (o->cur_win) XDestroyWindow(o->dpy, o->cur_win);
    if (o->dpy) XCloseDisplay(o->dpy);
}

/* Redraw the HUD only while something on it animates (or when it changed). */
static int hud_animating(Overlay *o, double now) {
    if (o->state == ST_LISTENING || o->state == ST_THINKING || o->state == ST_WORKING) return 1;
    if (o->user_speaking || o->agent_speaking) return 1;
    if (o->say[0] && o->say_until > now && o->say_until - now < 0.5) return 1;
    if (o->transcript_text[0] && o->transcript_until > now
        && (!o->transcript_final || o->transcript_until - now < 0.5)) return 1;
    return 0;
}

/* Redraw the Drop only while it flies, pulses, ripples, listens or records. */
static int cursor_animating(Overlay *o, double now) {
    if (o->flying || o->trail_count > 0 || o->ripple_live) return 1;
    if (o->recording || o->user_speaking || o->agent_speaking) return 1;
    if (o->state == ST_LISTENING || o->state == ST_THINKING || o->state == ST_WORKING) return 1;
    if (o->state == ST_DONE && now - o->state_since < 0.7) return 1;
    if (fabs(o->mic_level) > 0.0005) return 1;
    return 0;
}

int main(void) {
    Overlay o;
    if (!overlay_init(&o)) return 1;

    int flags = fcntl(STDIN_FILENO, F_GETFL, 0);
    if (flags >= 0) fcntl(STDIN_FILENO, F_SETFL, flags | O_NONBLOCK);

    while (!o.quit) {
        double now = clock_now();
        int animating = hud_animating(&o, now) || cursor_animating(&o, now);
        /* ~30 fps while animating, lazy wakeups while the overlay is still. */
        int timeout_ms = animating ? 33 : 120;
        struct pollfd pfd;
        pfd.fd = STDIN_FILENO;
        pfd.events = POLLIN;
        pfd.revents = 0;
        int pr = poll(&pfd, 1, timeout_ms);
        now = clock_now();
        if (pr < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (pr > 0) {
            if (pfd.revents & (POLLHUP | POLLERR | POLLNVAL)) {
                /* Drain anything left, then quit on EOF. */
                if (!read_stdin(&o, now)) break;
                if (pfd.revents & (POLLERR | POLLNVAL)) break;
                if (pfd.revents & POLLHUP) {
                    if (!read_stdin(&o, now)) break;
                    break;
                }
            } else if (pfd.revents & POLLIN) {
                if (!read_stdin(&o, now)) break;
            }
        }
        if (o.quit) break;
        /* Expose means part of a window needs its pixels again. */
        while (XPending(o.dpy) > 0) {
            XEvent ev;
            XNextEvent(o.dpy, &ev);
            if (ev.type == Expose) o.dirty = 1;
        }
        step_cursor(&o, now);
        int animate_now = hud_animating(&o, now) || cursor_animating(&o, now);
        if (o.dirty || animate_now) {
            draw_hud(&o, now);
            draw_cursor(&o, now);
            XFlush(o.dpy);
            o.dirty = 0;
        }
        o.last_frame = now;
    }
    overlay_shutdown(&o);
    return 0;
}
