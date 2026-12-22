package dev.retail;

import static dev.retail.Native.t;

import android.Manifest;
import android.app.Activity;
import android.app.AlertDialog;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.content.res.ColorStateList;
import android.database.Cursor;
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
import android.widget.EditText;
import android.widget.LinearLayout;
import android.widget.ProgressBar;
import android.widget.ScrollView;
import android.widget.TextView;
import android.widget.Toast;
import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.ArrayList;
import java.util.List;
import org.json.JSONArray;
import org.json.JSONObject;

/**
 * The one screen. Everything on it comes from the engine as text (view.rs), and is drawn again when
 * that changes. Nothing runs here while the app is not on the screen.
 */
public final class MainActivity extends Activity {
    private static final int ALLOW_VPN = 1;
    private static final int PICK_FILES = 2;
    private static final String RELEASES = "https://github.com/r2adkr/retail/releases/latest";
    private static final long CHECK_EVERY_MS = 24 * 3600_000L;

    private final Handler main = new Handler(Looper.getMainLooper());
    private LinearLayout column;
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
        column.setPadding(dp(16), dp(12), dp(16), dp(32));
        ScrollView scroll = new ScrollView(this);
        scroll.setFitsSystemWindows(true);
        scroll.setClipToPadding(true);
        scroll.addView(column);
        setContentView(scroll);

        code = field(t("Invite code"));
        code.setInputType(
                InputType.TYPE_CLASS_TEXT
                        | InputType.TYPE_TEXT_FLAG_MULTI_LINE
                        | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS);
        code.setMaxLines(4);
        name = field(t("This phone's name"));
        name.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS);
        name.setSingleLine(true);
        name.setText(phoneName());

        if (saved != null) {
            joining = saved.getBoolean("joining");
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

    /** Shared from another app: an invite code, or files */
    private void take(Intent intent) {
        String action = intent.getAction();
        if (Intent.ACTION_SEND.equals(action) || Intent.ACTION_SEND_MULTIPLE.equals(action)) {
            String text = intent.getStringExtra(Intent.EXTRA_TEXT);
            String invite = inviteIn(text);
            if (invite != null) {
                joining = true;
                code.setText(invite);
                return;
            }
            outgoing = new ArrayList<>();
            if (Intent.ACTION_SEND.equals(action)) {
                Uri one = intent.getParcelableExtra(Intent.EXTRA_STREAM);
                if (one != null) {
                    outgoing.add(one);
                }
            } else {
                List<Uri> many = intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM);
                if (many != null) {
                    outgoing.addAll(many);
                }
            }
        }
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
        String now = state + "|" + busy + "|" + wrong + "|" + joining + "|" + outgoing;
        if (now.equals(drawn)) {
            return;
        }
        drawn = now;
        // Joined: the form has done its work
        if (joining && joined && !busy && wrong == null && joinSent) {
            joining = false;
            joinSent = false;
            code.setText("");
        }
        column.removeAllViews();
        header();
        if (wrong != null) {
            notice(wrong, R.color.bad);
        }
        if (joining || !joined) {
            join(busy, joined);
            return;
        }
        status(busy);
        lines("error", R.color.bad);
        lines("conflict", R.color.fair);
        offers();
        update();
        if (!outgoing.isEmpty()) {
            notice(
                    t(state.optBoolean("running") ? "Send to a device" : "Connect first to send files."),
                    R.color.accent);
        }
        if (state.optBoolean("running")) {
            devices();
        }
        transfers();
        network(busy);
        TextView version = text("retail " + state.optString("version"), 12, R.color.dim);
        version.setGravity(Gravity.CENTER);
        add(column, version, 20);
    }

    private void header() {
        TextView title = text("retail", 24, R.color.text);
        title.setTypeface(Typeface.DEFAULT_BOLD);
        add(column, title, 4);
    }

    private void join(boolean busy, boolean joined) {
        LinearLayout card = card();
        add(card, heading(t("Join a network")), 0);
        add(card, text(t("Connect with an invite code to join the network."), 15, R.color.dim), 4);
        add(card, label(t("Invite code")), 16);
        LinearLayout row = new LinearLayout(this);
        row.setGravity(Gravity.CENTER_VERTICAL);
        detach(code);
        row.addView(code, new LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1));
        TextView paste = button(t("Paste"), false);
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
        LinearLayout.LayoutParams p =
                new LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT);
        p.leftMargin = dp(8);
        row.addView(paste, p);
        add(card, row, 4);
        add(
                card,
                text(t("From the network's administrator. It starts with retail1."), 13, R.color.dim),
                4);
        add(card, label(t("This phone's name")), 16);
        detach(name);
        add(card, name, 4);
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
            no.setOnClickListener(
                    v -> {
                        joining = false;
                        error = null;
                        RetailService.error = null;
                        draw();
                    });
            add(card, no, 8);
        }
    }

    private void status(boolean busy) {
        boolean running = state.optBoolean("running");
        LinearLayout card = card();
        LinearLayout row = new LinearLayout(this);
        row.setGravity(Gravity.CENTER_VERTICAL);
        row.addView(dot(tone(busy ? "fair" : state.optString("tone"))));
        TextView line = text(busy ? t("Connecting…") : state.optString("line"), 18, R.color.text);
        line.setTypeface(Typeface.DEFAULT_BOLD);
        row.addView(line);
        add(card, row, 0);
        String since = state.isNull("since") ? "" : state.optString("since");
        if (!since.isEmpty()) {
            add(card, text(since, 13, R.color.dim), 4);
        }
        JSONObject me = state.optJSONObject("me");
        if (me != null) {
            TextView who =
                    text(
                            t("This device") + "  " + me.optString("name") + " · " + me.optString("ip"),
                            15,
                            R.color.dim);
            who.setOnClickListener(v -> copy(me.optString("ip")));
            who.setPadding(0, dp(8), 0, dp(8));
            add(card, who, 4);
        }
        TextView go = button(running ? t("Disconnect") : t("Connect"), !running);
        go.setEnabled(!busy);
        go.setAlpha(busy ? 0.6f : 1);
        go.setOnClickListener(
                v -> {
                    if (running) {
                        request(Native.op("disconnect"));
                    } else {
                        connect(Native.op("connect"));
                    }
                });
        add(card, go, 12);
        if (state.optBoolean("exitUsed") && running) {
            TextView stop = button(t("Stop using exit node"), false);
            stop.setOnClickListener(v -> request(Native.op("exit", "key", "")));
            add(card, stop, 8);
        }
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

    private void offers() {
        JSONArray a = state.optJSONArray("offers");
        for (int i = 0; a != null && i < a.length(); i++) {
            JSONObject o = a.optJSONObject(i);
            LinearLayout card = card();
            add(card, text(o.optString("text"), 15, R.color.text), 0);
            LinearLayout row = new LinearLayout(this);
            TextView yes = button(t("Accept"), true);
            TextView no = button(t("Decline"), false);
            long id = o.optLong("id");
            yes.setOnClickListener(
                    v -> {
                        RetailService s = RetailService.current();
                        if (s != null) {
                            yes.setEnabled(false);
                            s.accept(id, o.optString("name"));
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
        add(card, text(state.optString("update"), 15, R.color.text), 0);
        TextView go = button(t("Update"), false);
        go.setOnClickListener(
                v -> {
                    try {
                        startActivity(new Intent(Intent.ACTION_VIEW, Uri.parse(RELEASES)));
                    } catch (android.content.ActivityNotFoundException e) {
                        copy(RELEASES);
                    }
                });
        add(card, go, 8);
    }

    private void devices() {
        add(column, section(t("Devices"), state.optString("count")), 24);
        JSONArray a = state.optJSONArray("peers");
        LinearLayout card = card(8);
        if (a == null || a.length() == 0) {
            add(card, text(t("No other devices yet."), 15, R.color.dim), 0);
            return;
        }
        for (int i = 0; i < a.length(); i++) {
            JSONObject p = a.optJSONObject(i);
            LinearLayout words = new LinearLayout(this);
            words.setOrientation(LinearLayout.VERTICAL);
            TextView name =
                    text(p.optString("name"), 16, p.optBoolean("online") ? R.color.text : R.color.dim);
            words.addView(name);
            words.addView(text(p.optString("line") + " · " + p.optString("ip"), 13, R.color.dim));
            row(card, tone(p.optString("tone")), words, v -> device(p));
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
        List<String> labels = new ArrayList<>();
        List<Runnable> actions = new ArrayList<>();
        labels.add(t("Copy IP address"));
        actions.add(() -> copy(p.optString("ip")));
        labels.add(t("Copy name"));
        actions.add(() -> copy(p.optString("name")));
        if (p.optBoolean("files")) {
            labels.add(t("Send files…"));
            actions.add(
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
            labels.add(t("Stop using exit node"));
            actions.add(() -> request(Native.op("exit", "key", "")));
        } else if (p.optBoolean("exit")) {
            labels.add(t("Use as exit node"));
            actions.add(() -> request(Native.op("exit", "key", p.optString("key"))));
        }
        if (p.optBoolean("canWake")) {
            labels.add(t("Wake up"));
            actions.add(() -> request(Native.op("wake", "key", p.optString("name"))));
        }
        // A dialog shows a message or a list, not both: the title holds the facts
        LinearLayout title = new LinearLayout(this);
        title.setOrientation(LinearLayout.VERTICAL);
        title.setPadding(dp(24), dp(20), dp(24), dp(8));
        TextView name = text(p.optString("name"), 20, R.color.text);
        name.setTypeface(Typeface.DEFAULT_BOLD);
        title.addView(name);
        String why = p.optString("why");
        title.addView(text(p.optString("line") + (why.isEmpty() ? "" : "\n" + why), 14, R.color.dim));
        title.addView(
                text(
                        t("Sent") + " " + p.optString("sent") + " · " + t("Received") + " " + p.optString("received"),
                        14,
                        R.color.dim));
        new AlertDialog.Builder(this)
                .setCustomTitle(title)
                .setItems(labels.toArray(new String[0]), (d, i) -> actions.get(i).run())
                .setNegativeButton(t("Close"), null)
                .show();
    }

    private void transfers() {
        JSONArray a = state.optJSONArray("transfers");
        if (a == null || a.length() == 0) {
            return;
        }
        add(column, section(t("Transfers"), ""), 24);
        LinearLayout card = card(8);
        boolean finished = false;
        for (int i = a.length() - 1; i >= 0; i--) {
            JSONObject o = a.optJSONObject(i);
            add(card, text(o.optString("text"), 15, o.optBoolean("failed") ? R.color.bad : R.color.text), i == a.length() - 1 ? 0 : 12);
            if (o.optBoolean("finished")) {
                finished = true;
            } else {
                ProgressBar bar =
                        new ProgressBar(this, null, android.R.attr.progressBarStyleHorizontal);
                bar.setMax(1000);
                bar.setProgress((int) (1000 * o.optLong("done") / Math.max(1, o.optLong("total"))));
                bar.setProgressTintList(ColorStateList.valueOf(getColor(R.color.accent)));
                add(card, bar, 6);
            }
        }
        if (finished) {
            TextView clear = button(t("Clear"), false);
            clear.setOnClickListener(v -> request(Native.op("clear")));
            add(card, clear, 12);
        }
    }

    private void network(boolean busy) {
        add(column, section(t("Network"), ""), 24);
        LinearLayout card = card(8);
        JSONArray a = state.optJSONArray("servers");
        for (int i = 0; a != null && i < a.length(); i++) {
            JSONObject s = a.optJSONObject(i);
            boolean current = s.optBoolean("current");
            LinearLayout words = new LinearLayout(this);
            words.setOrientation(LinearLayout.VERTICAL);
            words.addView(text(s.optString("name"), 16, R.color.text));
            if (current) {
                words.addView(text(t("Current"), 13, R.color.dim));
            }
            row(card, R.color.line, words, v -> server(s, current));
        }
        TextView more = button(t("Join a network"), false);
        more.setEnabled(!busy);
        more.setOnClickListener(
                v -> {
                    joining = true;
                    joinSent = false;
                    draw();
                });
        add(card, more, 8);
    }

    private void server(JSONObject s, boolean current) {
        String url = s.optString("server");
        AlertDialog.Builder b = new AlertDialog.Builder(this).setTitle(s.optString("name"));
        if (current) {
            b.setPositiveButton(t("Log out"), (d, i) -> request(Native.op("logout")));
        } else {
            b.setPositiveButton(t("Switch"), (d, i) -> connect(Native.op("switch", "server", url)));
            b.setNeutralButton(
                    t("Remove from list"), (d, i) -> request(Native.op("forget", "server", url)));
        }
        b.setNegativeButton(t("Cancel"), null).show();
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
            default:
                return R.color.off;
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

    private TextView text(String s, float size, int color) {
        TextView v = new TextView(this);
        v.setText(s);
        v.setTextSize(size);
        v.setTextColor(getColor(color));
        v.setLineSpacing(dp(2), 1);
        return v;
    }

    private TextView heading(String s) {
        TextView v = text(s, 18, R.color.text);
        v.setTypeface(Typeface.DEFAULT_BOLD);
        return v;
    }

    private TextView label(String s) {
        TextView v = text(s, 13, R.color.text);
        v.setTypeface(Typeface.DEFAULT_BOLD);
        return v;
    }

    private View section(String title, String more) {
        LinearLayout row = new LinearLayout(this);
        row.setGravity(Gravity.CENTER_VERTICAL);
        row.setPadding(dp(4), 0, dp(4), 0);
        TextView t = label(title);
        row.addView(t, new LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1));
        row.addView(text(more, 13, R.color.dim));
        return row;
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

    private void row(LinearLayout card, int color, View words, View.OnClickListener press) {
        LinearLayout row = new LinearLayout(this);
        row.setGravity(Gravity.CENTER_VERTICAL);
        row.setMinimumHeight(dp(56));
        row.addView(dot(color));
        row.addView(words, new LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1));
        row.setOnClickListener(press);
        row.setBackground(
                new RippleDrawable(
                        ColorStateList.valueOf(getColor(R.color.line)), null, shape(R.color.card, 12)));
        add(card, row, 0);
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
