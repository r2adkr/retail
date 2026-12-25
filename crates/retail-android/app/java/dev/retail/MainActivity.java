package dev.retail;

import static dev.retail.Native.t;

import android.Manifest;
import android.app.Activity;
import android.app.AlertDialog;
import android.app.Dialog;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.content.res.ColorStateList;
import android.content.res.Configuration;
import android.database.Cursor;
import android.graphics.Color;
import android.graphics.Typeface;
import android.graphics.drawable.GradientDrawable;
import android.graphics.drawable.RippleDrawable;
import android.net.Uri;
import android.net.VpnService;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.ParcelFileDescriptor;
import android.provider.OpenableColumns;
import android.provider.Settings;
import android.text.InputType;
import android.text.TextUtils;
import android.view.Gravity;
import android.view.MotionEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.widget.EditText;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.ProgressBar;
import android.widget.ScrollView;
import android.widget.Switch;
import android.widget.TextView;
import android.widget.Toast;
import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

/**
 * The app's screen: the connection, the exit node and the devices. What is not for every day is a
 * press away, in a device's sheet or in the settings. Everything on it comes from the engine as text
 * (view.rs), and is drawn again when that changes. Nothing runs here while the app is not on the
 * screen.
 */
public final class MainActivity extends Activity {
    private static final int ALLOW_VPN = 1;
    private static final int PICK_FILES = 2;
    private static final String RELEASES = "https://github.com/r2adkr/retail/releases/latest";
    private static final long CHECK_EVERY_MS = 24 * 3600_000L;

    private final Handler main = new Handler(Looper.getMainLooper());
    private LinearLayout column;
    private ScrollView scroll;
    /** The settings are shown, not the devices */
    private boolean settings;
    private boolean shown;
    private JSONObject state = new JSONObject();
    private String drawn = "";
    /** What a request of this screen failed with */
    private String error;
    private int working;

    // Kept over redraws, or typing would be lost
    private boolean joining;
    /** The form's code was sent. Static: Android may make this screen anew meanwhile */
    private static boolean joinSent;
    private EditText code;
    private EditText name;

    /** To send once a device is chosen */
    private List<Uri> outgoing = new ArrayList<>();
    /** The device files are being picked for */
    private JSONObject target;
    /** What to do once Android allows the VPN */
    private JSONObject afterVpn;

    @Override
    protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        error = Native.init(this);

        column = new LinearLayout(this);
        column.setOrientation(LinearLayout.VERTICAL);
        scroll = new ScrollView(this);
        scroll.setFitsSystemWindows(true);
        scroll.setClipToPadding(true);
        scroll.addView(column);
        setContentView(scroll);

        code = field(t("Invite code"));
        code.setInputType(
                InputType.TYPE_CLASS_TEXT
                        | InputType.TYPE_TEXT_FLAG_MULTI_LINE
                        | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS);
        code.setMinLines(2);
        code.setMaxLines(4);
        name = field(t("This phone's name"));
        name.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS);
        name.setSingleLine(true);
        name.setText(phoneName());

        if (saved != null) {
            joining = saved.getBoolean("joining");
            settings = saved.getBoolean("settings");
            code.setText(saved.getString("code", ""));
            name.setText(saved.getString("name", phoneName()));
            try {
                afterVpn = saved.containsKey("vpn") ? new JSONObject(saved.getString("vpn")) : null;
                target =
                        saved.containsKey("target")
                                ? new JSONObject(saved.getString("target"))
                                : null;
            } catch (org.json.JSONException e) {
                throw new IllegalArgumentException(e);
            }
        } else {
            take(getIntent());
        }
    }

    @Override
    protected void onSaveInstanceState(Bundle out) {
        super.onSaveInstanceState(out);
        out.putBoolean("joining", joining);
        out.putBoolean("settings", settings);
        out.putString("code", code.getText().toString());
        out.putString("name", name.getText().toString());
        if (afterVpn != null) {
            out.putString("vpn", afterVpn.toString());
        }
        if (target != null) {
            out.putString("target", target.toString());
        }
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        take(intent);
        drawn = "";
    }

    @Override
    public void onConfigurationChanged(Configuration now) {
        super.onConfigurationChanged(now);
        drawn = "";
        draw();
    }

    @Override
    public void onBackPressed() {
        if (joining && state.optBoolean("joined")) {
            leaveJoining();
        } else if (settings && state.optBoolean("joined")) {
            show(false);
        } else {
            super.onBackPressed();
        }
    }

    private void show(boolean settings) {
        this.settings = settings;
        draw();
        scroll.scrollTo(0, 0);
    }

    private void leaveJoining() {
        joining = false;
        error = null;
        RetailService.error = null;
        draw();
    }

    /** Shared from another app: an invite code, or files */
    private void take(Intent intent) {
        String action = intent.getAction();
        if (Intent.ACTION_SEND.equals(action) || Intent.ACTION_SEND_MULTIPLE.equals(action)) {
            String invite = null;
            List<Uri> files = new ArrayList<>();
            try {
                invite = inviteIn(intent.getStringExtra(Intent.EXTRA_TEXT));
                files = shared(intent);
            } catch (RuntimeException e) {
                // Any app can start this one, with anything inside
                android.util.Log.w("retail", "reading what was shared", e);
            }
            if (invite != null) {
                joining = true;
                code.setText(invite);
                return;
            }
            outgoing = files;
            settings = false;
        }
    }

    /**
     * Only what another app hands out itself ("content:"). A "file:" address could name a file of
     * this app, such as its keys, which the app that made it could not open.
     */
    private static List<Uri> shared(Intent intent) {
        List<Uri> files = new ArrayList<>();
        Bundle extras = intent.getExtras();
        Object what = extras == null ? null : extras.get(Intent.EXTRA_STREAM);
        List<?> all = what instanceof List ? (List<?>) what : Collections.singletonList(what);
        for (Object o : all) {
            if (o instanceof Uri && "content".equals(((Uri) o).getScheme())) {
                files.add((Uri) o);
            }
        }
        return files;
    }

    /** The code alone, from a message that may say more */
    private static String inviteIn(String text) {
        if (text != null) {
            for (String word : text.split("\\s+")) {
                if (word.startsWith("retail1")) {
                    return word;
                }
            }
        }
        return null;
    }

    /** The name the user gave the phone if a server can use it, else the model */
    private String phoneName() {
        String s = Settings.Global.getString(getContentResolver(), Settings.Global.DEVICE_NAME);
        return s != null && s.matches(".*[A-Za-z0-9].*") ? s : Build.MODEL;
    }

    private boolean touched;

    @Override
    public boolean dispatchTouchEvent(MotionEvent e) {
        int what = e.getActionMasked();
        touched = what != MotionEvent.ACTION_UP && what != MotionEvent.ACTION_CANCEL;
        return super.dispatchTouchEvent(e);
    }

    // The engine

    private final Runnable look =
            new Runnable() {
                @Override
                public void run() {
                    if (!shown) {
                        return;
                    }
                    Native.BACKGROUND.execute(
                            () -> {
                                JSONObject s = Native.status();
                                main.post(
                                        () -> {
                                            state = s;
                                            draw();
                                            main.removeCallbacks(this);
                                            main.postDelayed(this, 1000);
                                        });
                            });
                }
            };

    @Override
    protected void onStart() {
        super.onStart();
        shown = true;
        look.run();
        long last = getPreferences(0).getLong("checked", 0);
        if (Math.abs(System.currentTimeMillis() - last) > CHECK_EVERY_MS) {
            Native.BACKGROUND.execute(
                    () -> {
                        if (Native.request(Native.op("check")) == null) {
                            getPreferences(0)
                                    .edit()
                                    .putLong("checked", System.currentTimeMillis())
                                    .apply();
                        }
                    });
        }
    }

    @Override
    protected void onStop() {
        shown = false;
        main.removeCallbacks(look);
        super.onStop();
    }

    private void request(JSONObject request) {
        error = null;
        RetailService.error = null;
        working++;
        draw();
        Native.BACKGROUND.execute(
                () -> {
                    String failed = Native.request(request);
                    RetailService s = RetailService.current();
                    if (s != null) {
                        s.settle();
                    }
                    main.post(
                            () -> {
                                working--;
                                error = failed;
                                look.run();
                            });
                });
    }

    /** For requests that open the tunnel */
    private void connect(JSONObject request) {
        error = null;
        Intent ask = VpnService.prepare(this);
        if (ask != null) {
            afterVpn = request;
            startActivityForResult(ask, ALLOW_VPN);
            return;
        }
        if (Build.VERSION.SDK_INT >= 33
                && checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS)
                        != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(new String[] {Manifest.permission.POST_NOTIFICATIONS}, 0);
        }
        RetailService.start(this, request);
        draw();
    }

    @Override
    protected void onActivityResult(int asked, int result, Intent data) {
        if (asked == ALLOW_VPN && afterVpn != null) {
            JSONObject request = afterVpn;
            afterVpn = null;
            if (result == RESULT_OK) {
                connect(request);
            } else {
                error = t("Android did not allow the VPN. Press Connect and allow it.");
                drawn = "";
            }
        } else if (asked == PICK_FILES && result == RESULT_OK && data != null && target != null) {
            List<Uri> files = new ArrayList<>();
            ClipData many = data.getClipData();
            for (int i = 0; many != null && i < many.getItemCount(); i++) {
                files.add(many.getItemAt(i).getUri());
            }
            if (files.isEmpty() && data.getData() != null) {
                files.add(data.getData());
            }
            send(files, target);
        }
    }

    private void send(List<Uri> files, JSONObject to) {
        Context app = getApplicationContext();
        for (Uri file : files) {
            Native.BACKGROUND.execute(
                    () -> {
                        String name = file.getLastPathSegment();
                        long size = -1;
                        try (Cursor c = app.getContentResolver().query(file, null, null, null, null)) {
                            if (c != null && c.moveToFirst()) {
                                int n = c.getColumnIndex(OpenableColumns.DISPLAY_NAME);
                                int s = c.getColumnIndex(OpenableColumns.SIZE);
                                name = n >= 0 && !c.isNull(n) ? c.getString(n) : name;
                                size = s >= 0 && !c.isNull(s) ? c.getLong(s) : size;
                            }
                        } catch (RuntimeException e) {
                            android.util.Log.w("retail", "asking for a file's name", e);
                        }
                        String failed = null;
                        File copy = null;
                        try {
                            ParcelFileDescriptor fd = app.getContentResolver().openFileDescriptor(file, "r");
                            if (fd.getStatSize() >= 0) {
                                size = fd.getStatSize();
                            } else if (size < 0) {
                                // Made as it is read: the receiver wants to know the size first
                                copy = File.createTempFile("send", null, app.getCacheDir());
                                copyTo(new ParcelFileDescriptor.AutoCloseInputStream(fd), copy);
                                size = copy.length();
                                fd = ParcelFileDescriptor.open(copy, ParcelFileDescriptor.MODE_READ_ONLY);
                            }
                            JSONObject r =
                                    Native.sendFile(
                                            to.optString("ip"),
                                            to.optString("name"),
                                            name,
                                            fd.detachFd(),
                                            size);
                            failed = r.optString("error", null);
                        } catch (IOException | RuntimeException e) {
                            android.util.Log.w("retail", "sending a file", e);
                            failed = name + ": " + e.getMessage();
                        } finally {
                            if (copy != null) {
                                copy.delete();
                            }
                        }
                        String text = failed;
                        if (text != null) {
                            main.post(() -> Toast.makeText(app, text, Toast.LENGTH_LONG).show());
                        }
                    });
        }
    }

    private static void copyTo(InputStream from, File to) throws IOException {
        try (InputStream in = from;
                OutputStream out = new FileOutputStream(to)) {
            byte[] buf = new byte[1 << 16];
            for (int n; (n = in.read(buf)) > 0; ) {
                out.write(buf, 0, n);
            }
        }
    }

    // The screen

    private int dp(float v) {
        return Math.round(v * getResources().getDisplayMetrics().density);
    }

    private void draw() {
        // A button must not go away under a finger; `look` draws soon after
        if (isDestroyed() || touched) {
            return;
        }
        boolean busy = working > 0 || RetailService.busy;
        String wrong = error != null ? error : RetailService.error;
        boolean joined = state.optBoolean("joined");
        boolean own = RetailService.takesOwnFiles(this, state.optString("server"));
        String now =
                state + "|" + busy + "|" + wrong + "|" + joining + "|" + settings + "|" + outgoing + "|"
                        + own + "|" + RetailService.TAKEN;
        if (now.equals(drawn)) {
            return;
        }
        drawn = now;
        // Joined: the form has done its work
        if (joining && joined && !busy && wrong == null && joinSent) {
            joining = false;
            joinSent = false;
            settings = false;
            code.setText("");
        }
        // Lines as long as a tablet is wide are hard to read
        int side = Math.max(16, (getResources().getConfiguration().screenWidthDp - 600) / 2);
        column.setPadding(dp(side), dp(8), dp(side), dp(32));
        column.removeAllViews();
        if (joining || !joined) {
            welcome();
            wrong(wrong);
            join(busy, joined);
            return;
        }
        if (settings) {
            bar(t("Settings"), true);
            wrong(wrong);
            settings(busy);
            return;
        }
        bar("retail", false);
        wrong(wrong);
        status(busy);
        lines("error", R.color.bad);
        lines("conflict", R.color.fair);
        asks();
        offers();
        update();
        if (!outgoing.isEmpty()) {
            sending();
        }
        if (state.optBoolean("running")) {
            exit();
            devices();
        }
        transfers();
    }

    private void wrong(String message) {
        if (message != null) {
            notice(message, R.color.bad);
        }
    }

    /** The top line: the way to the settings, or back from them */
    private void bar(String name, boolean back) {
        LinearLayout bar = new LinearLayout(this);
        bar.setGravity(Gravity.CENTER_VERTICAL);
        TextView title = text(name, 22, R.color.text);
        title.setTypeface(Typeface.DEFAULT_BOLD);
        LinearLayout.LayoutParams rest =
                new LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1);
        View go = round(back ? R.drawable.back : R.drawable.settings, back ? t("Back") : t("Settings"));
        go.setOnClickListener(v -> show(!back));
        if (back) {
            bar.addView(go);
            rest.leftMargin = dp(4);
            bar.addView(title, rest);
            bar.setPadding(0, 0, dp(4), 0);
        } else {
            title.setPadding(dp(4), 0, 0, 0);
            bar.addView(title, rest);
            bar.addView(go);
        }
        add(column, bar, 0);
    }

    /** With no network yet: what to do first */
    private void welcome() {
        ImageView icon = new ImageView(this);
        icon.setImageResource(R.mipmap.ic_launcher);
        // Square where the phone does not shape icons itself
        icon.setBackground(shape(R.color.blue, 18));
        icon.setClipToOutline(true);
        LinearLayout head = words();
        head.setGravity(Gravity.CENTER_HORIZONTAL);
        head.addView(icon, new LinearLayout.LayoutParams(dp(64), dp(64)));
        TextView title = text(t("Join a network"), 24, R.color.text);
        title.setTypeface(Typeface.DEFAULT_BOLD);
        title.setGravity(Gravity.CENTER);
        add(head, title, 16);
        TextView what =
                text(t("Connect with an invite code to join the network."), 15, R.color.dim);
        what.setGravity(Gravity.CENTER);
        add(head, what, 4);
        add(column, head, 32);
    }

    private void join(boolean busy, boolean joined) {
        LinearLayout card = card(24);
        TextView paste = pill(t("Paste"), false);
        paste.setOnClickListener(
                v -> {
                    ClipData clip = getSystemService(ClipboardManager.class).getPrimaryClip();
                    CharSequence s =
                            clip == null || clip.getItemCount() == 0
                                    ? null
                                    : clip.getItemAt(0).coerceToText(this);
                    if (s != null) {
                        String invite = inviteIn(s.toString());
                        code.setText(invite == null ? s.toString().trim() : invite);
                    }
                });
        add(card, beside(label(t("Invite code")), paste), 0);
        detach(code);
        add(card, code, 8);
        add(
                card,
                text(t("From the network's administrator. It starts with retail1."), 13, R.color.dim),
                6);
        add(card, label(t("This phone's name")), 20);
        detach(name);
        add(card, name, 8);
        TextView go = button(busy ? t("Connecting…") : t("Join"), true);
        go.setEnabled(!busy);
        go.setAlpha(busy ? 0.6f : 1);
        go.setOnClickListener(
                v -> {
                    joinSent = true;
                    connect(
                            Native.op(
                                    "join",
                                    "code",
                                    code.getText().toString(),
                                    "name",
                                    name.getText().toString()));
                });
        add(card, go, 20);
        if (joined) {
            TextView no = button(t("Cancel"), false);
            no.setOnClickListener(v -> leaveJoining());
            add(card, no, 8);
        }
    }

    /** The connection: seen from its colour, and turned on and off here */
    private void status(boolean busy) {
        boolean running = state.optBoolean("running");
        String now = busy ? "fair" : state.optString("tone");
        // The app's own colour when all is well; green is for the devices' dots
        String tone = now.equals("good") ? "blue" : now;
        // "Connected · internet via exit node": the rest goes below, or it breaks anywhere
        String[] line = (busy ? t("Connecting…") : state.optString("line")).split(" · ", 2);
        TextView title = text(line[0], 22, R.color.text);
        title.setTypeface(Typeface.DEFAULT_BOLD);
        JSONObject me = state.optJSONObject("me");
        LinearLayout card = list(8);
        card.setBackground(shape(back(tone), 24));
        LinearLayout words = words();
        words.addView(title);
        if (line.length > 1) {
            words.addView(text(line[1], 14, R.color.text));
        }

        if (!running) {
            card.setPadding(dp(20), dp(28), dp(20), dp(20));
            card.setGravity(Gravity.CENTER_HORIZONTAL);
            card.addView(badge(R.drawable.power, tone, 72));
            title.setGravity(Gravity.CENTER);
            add(card, words, 16);
            if (me != null) {
                TextView who =
                        text(me.optString("name") + " · " + me.optString("ip"), 14, R.color.dim);
                who.setGravity(Gravity.CENTER);
                add(card, who, 4);
            }
            TextView go = button(t("Connect"), true);
            go.setEnabled(!busy);
            go.setAlpha(busy ? 0.6f : 1);
            go.setOnClickListener(v -> connect(Native.op("connect")));
            add(card, go, 24);
            return;
        }

        String since = state.isNull("since") ? "" : state.optString("since");
        if (!since.isEmpty()) {
            words.addView(text(since, 13, R.color.dim));
        }
        Switch on = toggle(true, tone(tone));
        on.setEnabled(!busy);
        on.setContentDescription(t("Disconnect"));
        // A slide is no click. Posted: a slide ends inside the touch, and the redraw removes the
        // switch.
        on.setOnCheckedChangeListener(
                (v, checked) -> main.post(() -> request(Native.op("disconnect"))));
        LinearLayout top = beside(words, on);
        View badge = badge(tone.equals("bad") ? R.drawable.warning : R.drawable.check, tone, 48);
        LinearLayout.LayoutParams p = new LinearLayout.LayoutParams(dp(48), dp(48));
        p.rightMargin = dp(14);
        top.addView(badge, 0, p);
        top.setPadding(dp(16), dp(18), dp(16), dp(14));
        add(card, top, 0);
        if (me != null) {
            LinearLayout mine =
                    beside(text(me.optString("name"), 14, R.color.dim), address(me.optString("ip")));
            mine.setMinimumHeight(dp(48));
            mine.setPadding(dp(18), 0, dp(16), dp(6));
            mine.setOnClickListener(v -> copy(me.optString("ip")));
            mine.setBackground(press(null, 0));
            add(card, mine, 0);
        }
    }

    /** An address, and that a press copies it */
    private View address(String ip) {
        LinearLayout row = new LinearLayout(this);
        row.setGravity(Gravity.CENTER_VERTICAL);
        row.addView(text(ip, 15, R.color.text));
        LinearLayout.LayoutParams p = new LinearLayout.LayoutParams(dp(18), dp(18));
        p.leftMargin = dp(8);
        row.addView(icon(R.drawable.copy, R.color.dim), p);
        return row;
    }

    /** Which device the internet goes through, where there is one that offers it */
    private void exit() {
        JSONArray a = state.optJSONArray("peers");
        List<JSONObject> offered = new ArrayList<>();
        String used = null;
        for (int i = 0; a != null && i < a.length(); i++) {
            JSONObject p = a.optJSONObject(i);
            if (p.optBoolean("exitUsed")) {
                used = p.optString("name");
            }
            if (p.optBoolean("exit") || p.optBoolean("exitUsed")) {
                offered.add(p);
            }
        }
        boolean on = state.optBoolean("exitUsed");
        if (offered.isEmpty() && !on) {
            return;
        }
        LinearLayout words = words();
        words.addView(text(t("Exit node"), 13, R.color.dim));
        TextView which = text(used == null ? t("None") : used, 16, R.color.text);
        which.setTypeface(Typeface.DEFAULT_BOLD);
        words.addView(which);
        LinearLayout card = list(12);
        row(card, badge(R.drawable.globe, on ? "accent" : "off", 40), words, chevron(), v -> exits(offered, on));
    }

    private void exits(List<JSONObject> offered, boolean on) {
        Sheet sheet = new Sheet();
        sheet.title(t("Exit node"));
        LinearLayout card = sheet.list();
        View none = on ? null : icon(R.drawable.check, R.color.accent);
        row(
                card,
                null,
                text(t("None"), 16, R.color.text),
                none,
                v -> {
                    sheet.dismiss();
                    if (on) {
                        request(Native.op("exit", "key", ""));
                    }
                });
        for (JSONObject p : offered) {
            boolean used = p.optBoolean("exitUsed");
            LinearLayout words = words();
            words.addView(text(p.optString("name"), 16, R.color.text));
            words.addView(text(p.optString("path"), 13, R.color.dim));
            row(
                    card,
                    null,
                    words,
                    used ? icon(R.drawable.check, R.color.accent) : null,
                    v -> {
                        sheet.dismiss();
                        if (!used) {
                            request(Native.op("exit", "key", p.optString("key")));
                        }
                    });
        }
        sheet.show();
    }

    private void lines(String what, int color) {
        JSONArray a = state.optJSONArray(what);
        if (a != null) {
            String hint = a.optString(1);
            notice(a.optString(0) + (hint.isEmpty() ? "" : "\n" + hint), color);
        }
    }

    private void notice(String message, int color) {
        LinearLayout card = card();
        add(card, text(message, 15, color), 0);
    }

    /** Files shared from another app wait for a device */
    private void sending() {
        LinearLayout card = card();
        TextView no = pill(t("Cancel"), false);
        no.setOnClickListener(
                v -> {
                    outgoing = new ArrayList<>();
                    draw();
                });
        boolean running = state.optBoolean("running");
        TextView what =
                text(t(running ? "Send to a device" : "Connect first to send files."), 16, R.color.text);
        what.setTypeface(Typeface.DEFAULT_BOLD);
        add(card, beside(what, no), 0);
    }

    /** What the network's server changed and the user has to allow */
    private void asks() {
        JSONArray a = state.optJSONArray("asks");
        for (int i = 0; a != null && i < a.length(); i++) {
            JSONObject q = a.optJSONObject(i);
            LinearLayout card = card();
            TextView title = text(q.optString("title"), 15, R.color.text);
            title.setTypeface(Typeface.DEFAULT_BOLD);
            add(card, title, 0);
            add(card, text(q.optString("text"), 15, R.color.text), 6);
            JSONArray answers = q.optJSONArray("answers");
            // The one most will want comes last, and first here
            for (int j = answers == null ? 0 : answers.length(); j > 0; j--) {
                JSONObject answer = answers.optJSONObject(j - 1);
                TextView b = button(answer.optString("label"), answer.optBoolean("main"));
                b.setOnClickListener(
                        v -> {
                            try {
                                request(Native.op("trust").put("action", answer.optJSONObject("action")));
                            } catch (JSONException e) {
                                throw new IllegalArgumentException(e);
                            }
                        });
                add(card, b, j == answers.length() ? 12 : 8);
            }
        }
    }

    private void offers() {
        JSONArray a = state.optJSONArray("offers");
        for (int i = 0; a != null && i < a.length(); i++) {
            JSONObject o = a.optJSONObject(i);
            long id = o.optLong("id");
            if (RetailService.TAKEN.contains(id)) {
                continue;
            }
            LinearLayout card = card();
            add(card, text(o.optString("text"), 15, R.color.text), 0);
            LinearLayout row = new LinearLayout(this);
            TextView yes = button(t("Accept"), true);
            TextView no = button(t("Decline"), false);
            yes.setOnClickListener(
                    v -> {
                        RetailService s = RetailService.current();
                        if (s != null) {
                            s.accept(id, o.optString("name"));
                            // The card goes now, or Decline could still be pressed
                            draw();
                        }
                    });
            no.setOnClickListener(
                    v -> {
                        RetailService s = RetailService.current();
                        if (s != null) {
                            s.decline(id);
                        }
                    });
            row.addView(yes, new LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1));
            LinearLayout.LayoutParams p =
                    new LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1);
            p.leftMargin = dp(8);
            row.addView(no, p);
            add(card, row, 12);
        }
    }

    private void update() {
        if (state.isNull("update")) {
            return;
        }
        LinearLayout card = card();
        TextView go = pill(t("Update"), false);
        go.setOnClickListener(
                v -> {
                    try {
                        startActivity(new Intent(Intent.ACTION_VIEW, Uri.parse(RELEASES)));
                    } catch (android.content.ActivityNotFoundException e) {
                        copy(RELEASES);
                    }
                });
        add(card, beside(text(state.optString("update"), 15, R.color.text), go), 0);
    }

    private void devices() {
        section(t("Devices"), text(state.optString("count"), 13, R.color.dim));
        JSONArray a = state.optJSONArray("peers");
        if (a == null || a.length() == 0) {
            add(card(0), text(t("No other devices yet."), 15, R.color.dim), 0);
            return;
        }
        LinearLayout card = list(0);
        for (int i = 0; i < a.length(); i++) {
            JSONObject p = a.optJSONObject(i);
            LinearLayout words = words();
            TextView name =
                    text(p.optString("name"), 16, p.optBoolean("online") ? R.color.text : R.color.dim);
            name.setTypeface(Typeface.DEFAULT_BOLD);
            words.addView(name);
            words.addView(text(p.optString("ip"), 14, R.color.dim));
            TextView path = text(p.optString("path"), 13, R.color.dim);
            path.setSingleLine(true);
            path.setEllipsize(TextUtils.TruncateAt.END);
            path.setMaxWidth(dp(130));
            row(card, dot(tone(p.optString("tone"))), words, path, v -> device(p));
        }
    }

    private void device(JSONObject p) {
        if (!outgoing.isEmpty() && p.optBoolean("files")) {
            List<Uri> files = outgoing;
            outgoing = new ArrayList<>();
            send(files, p);
            draw();
            return;
        }
        Sheet sheet = new Sheet();
        sheet.title(p.optString("name"));
        LinearLayout how = beside(text(p.optString("line"), 15, R.color.dim), null);
        how.addView(dot(tone(p.optString("tone"))), 0);
        add(sheet.column, how, 4);
        String why = p.optString("why");
        if (!why.isEmpty()) {
            add(sheet.column, text(why, 14, R.color.dim), 8);
        }

        LinearLayout actions = new LinearLayout(this);
        if (p.optBoolean("files")) {
            sheet.action(
                    actions,
                    R.drawable.send,
                    t("Send files…"),
                    () -> {
                        target = p;
                        Intent pick =
                                new Intent(Intent.ACTION_OPEN_DOCUMENT)
                                        .setType("*/*")
                                        .addCategory(Intent.CATEGORY_OPENABLE)
                                        .putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true);
                        startActivityForResult(pick, PICK_FILES);
                    });
        }
        if (p.optBoolean("exitUsed")) {
            sheet.action(
                    actions,
                    R.drawable.globe,
                    t("Stop using exit node"),
                    () -> request(Native.op("exit", "key", "")));
        } else if (p.optBoolean("exit")) {
            sheet.action(
                    actions,
                    R.drawable.globe,
                    t("Use as exit node"),
                    () -> request(Native.op("exit", "key", p.optString("key"))));
        }
        if (p.optBoolean("canWake")) {
            sheet.action(
                    actions,
                    R.drawable.power,
                    t("Wake up"),
                    () -> request(Native.op("wake", "key", p.optString("name"))));
        }
        if (actions.getChildCount() > 0) {
            add(sheet.column, actions, 20);
        }

        LinearLayout facts = sheet.list();
        for (String[] fact : new String[][] {{t("Address"), "ip"}, {t("Name"), "name"}}) {
            String value = p.optString(fact[1]);
            row(facts, null, text(fact[0], 15, R.color.dim), address(value), v -> copy(value));
        }
        for (String[] fact : new String[][] {{t("Sent"), "sent"}, {t("Received"), "received"}}) {
            TextView value = text(p.optString(fact[1]), 15, R.color.text);
            row(facts, null, text(fact[0], 15, R.color.dim), value, null);
        }
        sheet.show();
    }

    /** Comes up from below, over the devices */
    private final class Sheet {
        final Dialog dialog = new Dialog(MainActivity.this);
        final LinearLayout column = words();

        Sheet() {
            column.setPadding(dp(20), dp(12), dp(20), dp(24));
            View grip = new View(MainActivity.this);
            grip.setBackground(shape(R.color.line, 2));
            LinearLayout.LayoutParams p = new LinearLayout.LayoutParams(dp(36), dp(4));
            p.gravity = Gravity.CENTER_HORIZONTAL;
            p.bottomMargin = dp(16);
            column.addView(grip, p);
        }

        void title(String s) {
            TextView title = text(s, 22, R.color.text);
            title.setTypeface(Typeface.DEFAULT_BOLD);
            add(column, title, 0);
        }

        LinearLayout list() {
            LinearLayout list = words();
            list.setBackground(shape(R.color.back, 16));
            list.setClipToOutline(true);
            add(column, list, 20);
            return list;
        }

        void action(LinearLayout row, int image, String label, Runnable run) {
            LinearLayout tile = words();
            tile.setGravity(Gravity.CENTER);
            tile.setPadding(dp(8), dp(14), dp(8), dp(14));
            tile.setMinimumHeight(dp(84));
            tile.setBackground(press(shape(R.color.accent_back, 16), 16));
            tile.addView(icon(image, R.color.accent), new LinearLayout.LayoutParams(dp(24), dp(24)));
            TextView words = text(label, 13, R.color.accent);
            words.setTypeface(Typeface.DEFAULT_BOLD);
            words.setGravity(Gravity.CENTER);
            add(tile, words, 6);
            tile.setOnClickListener(
                    v -> {
                        dismiss();
                        run.run();
                    });
            LinearLayout.LayoutParams p =
                    new LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.MATCH_PARENT, 1);
            p.leftMargin = row.getChildCount() > 0 ? dp(8) : 0;
            row.addView(tile, p);
        }

        void dismiss() {
            dialog.dismiss();
        }

        void show() {
            ScrollView scroll = new ScrollView(MainActivity.this);
            GradientDrawable back = shape(R.color.card, 0);
            float r = dp(24);
            back.setCornerRadii(new float[] {r, r, r, r, 0, 0, 0, 0});
            scroll.setBackground(back);
            scroll.addView(column);
            dialog.requestWindowFeature(Window.FEATURE_NO_TITLE);
            dialog.setContentView(scroll);
            Window w = dialog.getWindow();
            w.setBackgroundDrawableResource(android.R.color.transparent);
            w.setGravity(Gravity.BOTTOM);
            if (Build.VERSION.SDK_INT >= 30) {
                // Down to the edge, with what is on it above the system's buttons
                WindowInsets around = MainActivity.this.scroll.getRootWindowInsets();
                int bar =
                        around == null
                                ? 0
                                : around.getInsets(WindowInsets.Type.navigationBars()).bottom;
                column.setPadding(dp(20), dp(12), dp(20), dp(24) + bar);
                w.getAttributes().setFitInsetsTypes(0);
                w.setDecorFitsSystemWindows(false);
                w.setNavigationBarColor(Color.TRANSPARENT);
                int light = WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS;
                w.getInsetsController()
                        .setSystemBarsAppearance(getResources().getBoolean(R.bool.light) ? light : 0, light);
            }
            w.setLayout(
                    Math.min(getResources().getDisplayMetrics().widthPixels, dp(640)),
                    ViewGroup.LayoutParams.WRAP_CONTENT);
            w.setWindowAnimations(android.R.style.Animation_InputMethod);
            dialog.show();
        }
    }

    private void transfers() {
        JSONArray a = state.optJSONArray("transfers");
        if (a == null || a.length() == 0) {
            return;
        }
        TextView clear = null;
        for (int i = 0; i < a.length(); i++) {
            if (a.optJSONObject(i).optBoolean("finished")) {
                clear = pill(t("Clear"), false);
                clear.setBackground(press(null, 22));
                clear.setPadding(dp(8), dp(8), dp(8), dp(8));
                clear.setOnClickListener(v -> request(Native.op("clear")));
                break;
            }
        }
        section(t("Transfers"), clear);
        LinearLayout card = card(0);
        for (int i = a.length() - 1; i >= 0; i--) {
            JSONObject o = a.optJSONObject(i);
            add(card, text(o.optString("text"), 15, o.optBoolean("failed") ? R.color.bad : R.color.text), i == a.length() - 1 ? 0 : 12);
            if (!o.optBoolean("finished")) {
                ProgressBar bar =
                        new ProgressBar(this, null, android.R.attr.progressBarStyleHorizontal);
                bar.setMax(1000);
                bar.setProgress((int) (1000 * o.optLong("done") / Math.max(1, o.optLong("total"))));
                bar.setProgressTintList(ColorStateList.valueOf(getColor(R.color.accent)));
                add(card, bar, 6);
            }
        }
    }

    private void settings(boolean busy) {
        JSONObject me = state.optJSONObject("me");
        if (me != null) {
            section(t("This device"), null);
            LinearLayout card = list(0);
            row(
                    card,
                    null,
                    text(me.optString("name"), 16, R.color.text),
                    address(me.optString("ip")),
                    v -> copy(me.optString("ip")));
            if (me.optBoolean("own")) {
                ownFiles(card, me.optString("ownDevices"));
            }
        }
        network(busy);
        TextView version = text("retail " + state.optString("version"), 13, R.color.dim);
        version.setGravity(Gravity.CENTER);
        add(column, version, 24);
    }

    private void ownFiles(LinearLayout card, String devices) {
        String server = state.optString("server");
        boolean on = RetailService.takesOwnFiles(this, server);
        LinearLayout words = words();
        words.addView(text(t("Always accept files from my devices"), 16, R.color.text));
        TextView whose = text(devices, 13, R.color.dim);
        whose.setMaxLines(2);
        whose.setEllipsize(TextUtils.TruncateAt.END);
        words.addView(whose);
        // Only shows the state: presses, slides and the screen reader go to the row
        Switch toggle = toggle(on, on ? R.color.accent : R.color.off);
        toggle.setClickable(false);
        toggle.setFocusable(false);
        toggle.setImportantForAccessibility(View.IMPORTANT_FOR_ACCESSIBILITY_NO);
        View row =
                row(
                        card,
                        null,
                        words,
                        toggle,
                        v -> {
                            RetailService.takeOwnFiles(this, server, !on);
                            draw();
                        });
        // Read out as a switch
        row.setAccessibilityDelegate(
                new View.AccessibilityDelegate() {
                    @Override
                    public void onInitializeAccessibilityNodeInfo(
                            View host, android.view.accessibility.AccessibilityNodeInfo info) {
                        super.onInitializeAccessibilityNodeInfo(host, info);
                        info.setClassName("android.widget.Switch");
                        info.setCheckable(true);
                        info.setChecked(on);
                    }
                });
    }

    private void network(boolean busy) {
        section(t("Network"), null);
        LinearLayout card = list(0);
        JSONArray a = state.optJSONArray("servers");
        for (int i = 0; a != null && i < a.length(); i++) {
            JSONObject s = a.optJSONObject(i);
            boolean current = s.optBoolean("current");
            LinearLayout words = words();
            words.addView(text(s.optString("name"), 16, R.color.text));
            if (current) {
                words.addView(text(t("Current"), 13, R.color.dim));
            }
            row(card, null, words, chevron(), v -> server(s, current));
        }
        View more =
                row(
                        card,
                        null,
                        text(t("Join a network"), 16, R.color.accent),
                        icon(R.drawable.plus, R.color.accent),
                        v -> {
                            joining = true;
                            joinSent = false;
                            draw();
                        });
        more.setEnabled(!busy);
        more.setAlpha(busy ? 0.6f : 1);
    }

    private void server(JSONObject s, boolean current) {
        String url = s.optString("server");
        AlertDialog.Builder b = new AlertDialog.Builder(this).setTitle(s.optString("name"));
        if (current) {
            b.setPositiveButton(t("Log out"), (d, i) -> leave(url, Native.op("logout")));
        } else {
            b.setPositiveButton(t("Switch"), (d, i) -> connect(Native.op("switch", "server", url)));
            b.setNeutralButton(
                    t("Remove from list"),
                    (d, i) -> leave(url, Native.op("forget", "server", url)));
        }
        b.setNegativeButton(t("Cancel"), null).show();
    }

    private void leave(String server, JSONObject request) {
        // Another network may be at this address later
        RetailService.takeOwnFiles(this, server, false);
        request(request);
    }

    private void copy(String text) {
        getSystemService(ClipboardManager.class).setPrimaryClip(ClipData.newPlainText("retail", text));
        // Android 13 and later show what was copied themselves
        if (Build.VERSION.SDK_INT < 33) {
            Toast.makeText(this, text, Toast.LENGTH_SHORT).show();
        }
    }

    // Parts of it

    private static int tone(String tone) {
        switch (tone) {
            case "good":
                return R.color.good;
            case "fair":
                return R.color.fair;
            case "bad":
                return R.color.bad;
            case "accent":
            case "blue":
                return R.color.accent;
            default:
                return R.color.off;
        }
    }

    /** The same, as what lies behind */
    private static int back(String tone) {
        switch (tone) {
            case "fair":
                return R.color.fair_back;
            case "bad":
                return R.color.bad_back;
            case "accent":
            case "blue":
                return R.color.accent_back;
            default:
                return R.color.card;
        }
    }

    private void add(LinearLayout to, View v, int above) {
        LinearLayout.LayoutParams p =
                new LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        p.topMargin = dp(above);
        to.addView(v, p);
    }

    private static void detach(View v) {
        if (v.getParent() != null) {
            ((ViewGroup) v.getParent()).removeView(v);
        }
    }

    private GradientDrawable shape(int color, float radius) {
        GradientDrawable d = new GradientDrawable();
        d.setColor(getColor(color));
        d.setCornerRadius(dp(radius));
        return d;
    }

    private LinearLayout card() {
        return card(12);
    }

    private LinearLayout card(int above) {
        LinearLayout card = new LinearLayout(this);
        card.setOrientation(LinearLayout.VERTICAL);
        card.setPadding(dp(16), dp(14), dp(16), dp(14));
        card.setBackground(shape(R.color.card, 16));
        add(column, card, above);
        return card;
    }

    private Switch toggle(boolean on, int color) {
        Switch s = new Switch(this);
        s.setChecked(on);
        s.setMinHeight(dp(48));
        // The system's own track is see-through
        GradientDrawable track = shape(color, 14);
        track.setSize(dp(50), dp(28));
        GradientDrawable thumb = shape(android.R.color.white, 14);
        thumb.setSize(dp(28), dp(28));
        thumb.setStroke(dp(4), getColor(color));
        s.setTrackDrawable(track);
        s.setThumbDrawable(thumb);
        s.setSwitchMinWidth(dp(50));
        s.setShowText(false);
        s.setBackground(null);
        return s;
    }

    /** A card of rows, which reach its edges */
    private LinearLayout list(int above) {
        LinearLayout card = card(above);
        card.setPadding(0, 0, 0, 0);
        card.setClipToOutline(true);
        return card;
    }

    private LinearLayout words() {
        LinearLayout words = new LinearLayout(this);
        words.setOrientation(LinearLayout.VERTICAL);
        return words;
    }

    private TextView text(String s, float size, int color) {
        TextView v = new TextView(this);
        v.setText(s);
        v.setTextSize(size);
        v.setTextColor(getColor(color));
        v.setLineSpacing(dp(2), 1);
        return v;
    }

    private TextView label(String s) {
        TextView v = text(s, 13, R.color.text);
        v.setTypeface(Typeface.DEFAULT_BOLD);
        return v;
    }

    private LinearLayout beside(View left, View right) {
        LinearLayout row = new LinearLayout(this);
        row.setGravity(Gravity.CENTER_VERTICAL);
        row.addView(left, new LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1));
        if (right != null) {
            LinearLayout.LayoutParams p =
                    new LinearLayout.LayoutParams(
                            ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
            p.leftMargin = dp(12);
            row.addView(right, p);
        }
        return row;
    }

    private void section(String title, View more) {
        LinearLayout row = beside(label(title), more);
        row.setPadding(dp(4), 0, dp(4), 0);
        // As high as a button in it, so that all are alike
        row.setMinimumHeight(dp(44));
        add(column, row, 12);
    }

    private ImageView icon(int image, int color) {
        ImageView v = new ImageView(this);
        v.setImageResource(image);
        v.setImageTintList(ColorStateList.valueOf(getColor(color)));
        return v;
    }

    /** A picture on a disc of its tone */
    private View badge(int image, String tone, int size) {
        boolean plain = tone.equals("off") || tone.equals("accent");
        ImageView v = icon(image, plain ? tone(tone) : R.color.on_tone);
        GradientDrawable d = shape(plain ? back(tone) : tone(tone), size / 2f);
        if (tone.equals("off")) {
            d.setColor(getColor(R.color.back));
        }
        v.setBackground(d);
        int in = dp(size * 0.26f);
        v.setPadding(in, in, in, in);
        LinearLayout.LayoutParams p = new LinearLayout.LayoutParams(dp(size), dp(size));
        if (size == 40) {
            p.rightMargin = dp(12);
        }
        v.setLayoutParams(p);
        return v;
    }

    /** A button that is only a picture, and says what it is to who cannot see it */
    private View round(int image, String what) {
        ImageView v = icon(image, R.color.text);
        v.setContentDescription(what);
        v.setPadding(dp(12), dp(12), dp(12), dp(12));
        v.setBackground(press(null, 24));
        v.setLayoutParams(new LinearLayout.LayoutParams(dp(48), dp(48)));
        return v;
    }

    private View chevron() {
        return icon(R.drawable.chevron, R.color.off);
    }

    private View dot(int color) {
        View v = new View(this);
        GradientDrawable d = new GradientDrawable();
        d.setShape(GradientDrawable.OVAL);
        d.setColor(getColor(color));
        v.setBackground(d);
        LinearLayout.LayoutParams p = new LinearLayout.LayoutParams(dp(10), dp(10));
        p.rightMargin = dp(12);
        v.setLayoutParams(p);
        return v;
    }

    /** One line of a list; `press` null: only what is in it can be pressed */
    private View row(
            LinearLayout card, View dot, View words, View end, View.OnClickListener press) {
        if (card.getChildCount() > 0) {
            View line = new View(this);
            line.setBackgroundColor(getColor(R.color.line));
            LinearLayout.LayoutParams p =
                    new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(1));
            p.leftMargin = dp(16);
            card.addView(line, p);
        }
        LinearLayout row = beside(words, end);
        row.setMinimumHeight(dp(64));
        row.setPadding(dp(16), dp(10), dp(16), dp(10));
        if (dot != null) {
            row.addView(dot, 0);
        }
        if (press != null) {
            row.setOnClickListener(press);
            row.setBackground(press(null, 0));
        }
        add(card, row, 0);
        return row;
    }

    /** What shows a touch, over `back` */
    private RippleDrawable press(GradientDrawable back, float radius) {
        GradientDrawable mask = new GradientDrawable();
        mask.setColor(Color.WHITE);
        mask.setCornerRadius(dp(radius));
        return new RippleDrawable(ColorStateList.valueOf(getColor(R.color.line)), back, mask);
    }

    /** A small button beside what it is for */
    private TextView pill(String label, boolean primary) {
        TextView v = button(label, primary);
        v.setTextSize(14);
        v.setMinHeight(dp(44));
        v.setPadding(dp(16), dp(8), dp(16), dp(8));
        v.setBackground(press(shape(primary ? R.color.blue : R.color.back, 22), 22));
        return v;
    }

    private TextView button(String label, boolean primary) {
        TextView v = text(label, 16, primary ? android.R.color.white : R.color.accent);
        v.setTypeface(Typeface.DEFAULT_BOLD);
        v.setGravity(Gravity.CENTER);
        v.setMinHeight(dp(48));
        v.setPadding(dp(16), dp(10), dp(16), dp(10));
        v.setEllipsize(TextUtils.TruncateAt.END);
        GradientDrawable back = shape(primary ? R.color.blue : R.color.back, 12);
        v.setBackground(
                new RippleDrawable(ColorStateList.valueOf(getColor(R.color.line)), back, null));
        // Read out as a button
        v.setAccessibilityDelegate(
                new View.AccessibilityDelegate() {
                    @Override
                    public void onInitializeAccessibilityNodeInfo(
                            View host, android.view.accessibility.AccessibilityNodeInfo info) {
                        super.onInitializeAccessibilityNodeInfo(host, info);
                        info.setClassName("android.widget.Button");
                    }
                });
        return v;
    }

    private EditText field(String what) {
        EditText e = new EditText(this);
        e.setContentDescription(what);
        e.setTextSize(16);
        e.setTextColor(getColor(R.color.text));
        e.setPadding(dp(14), dp(12), dp(14), dp(12));
        e.setMinHeight(dp(48));
        GradientDrawable back = shape(R.color.back, 12);
        back.setStroke(dp(1), getColor(R.color.line));
        e.setBackground(back);
        // The code lets a device in: not into the keyboard's or the system's memory
        e.setImeOptions(android.view.inputmethod.EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING);
        return e;
    }
}
