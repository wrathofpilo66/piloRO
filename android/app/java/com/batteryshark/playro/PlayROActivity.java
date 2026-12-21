// PlayRO's activity (android/README in docs/modern/and.md): Android's NativeActivity, which loads libplayro.so
// (android/host: the in-process rAthena servers and nostalRE's client, entered at android_main), plus the little
// that must run on the UI thread or needs a Java object:
//  - full screen: the system bars hidden (immersive; a swipe from the edge shows them for a moment), the screen kept on
//  - vibrate(ms, amplitude): the phone's haptics in touch play (the client's PadHaptic::phone), called from Rust (JNI)
//  - keyboard(show): the on-screen keyboard up or away when the game's text field takes or leaves it (NativeActivity's
//    own showSoftInput, which winit calls, is ignored on recent Android); its typing reaches the game as key events
//  - preview(text): the text being typed in a bar just above the keyboard (as iOS's keyboard bar): in landscape the
//    keyboard covers the game's field. A PopupWindow (its own window: the activity's surface is the game's), never
//    focusable or touchable, so the keys still go to the game
//  - allFiles() / askAllFiles(): "All files access", so the game files may sit in a folder any file manager reaches
//    (Download/PlayRO) rather than Android/data, which recent Android hides from file managers
//  - askGameFiles(title, text, offerAccess): the game files missing: where they go, "Allow access" to the page above
//  - battery(): percent and status for the menu's header
//  - safeInsets(): the display cutout's safe insets (left, top, right, bottom pixels), for the host's log
package com.batteryshark.playro;

import android.app.AlertDialog;
import android.app.NativeActivity;
import android.content.Intent;
import android.net.Uri;
import android.os.Environment;
import android.provider.Settings;
import android.content.Context;
import android.os.BatteryManager;
import android.os.Build;
import android.os.Bundle;
import android.os.VibrationEffect;
import android.os.Vibrator;
import android.os.VibratorManager;
import android.view.DisplayCutout;
import android.view.View;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.WindowManager;
import android.view.inputmethod.InputMethodManager;
import android.graphics.Color;
import android.graphics.drawable.GradientDrawable;
import android.util.TypedValue;
import android.view.Gravity;
import android.widget.PopupWindow;
import android.widget.TextView;
import android.util.Log;

public class PlayROActivity extends NativeActivity {
    private Vibrator vibrator;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        Log.e("PlayRO", "PlayROActivity.onCreate: NativeActivity starting, loading libplayro.so");
        super.onCreate(savedInstanceState);
        Log.e("PlayRO", "PlayROActivity.onCreate: super.onCreate done, libplayro.so loaded");
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        try {
            VibratorManager vm = (VibratorManager) getSystemService(Context.VIBRATOR_MANAGER_SERVICE);
            vibrator = vm != null ? vm.getDefaultVibrator() : null;
        } catch (Throwable t) {
            vibrator = null;
        }
        immersive();
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (hasFocus) {
            immersive();
        }
    }

    private void immersive() {
        WindowInsetsController c = getWindow().getInsetsController();
        if (c != null) {
            c.hide(WindowInsets.Type.systemBars());
            c.setSystemBarsBehavior(WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE);
        }
    }

    /** One tap or buzz: ms (0: a short tick), amplitude 1-255. Any thread. */
    public void vibrate(long ms, int amplitude) {
        Vibrator v = vibrator;
        if (v == null || !v.hasVibrator()) {
            return;
        }
        try {
            int amp = Math.max(1, Math.min(255, amplitude));
            if (ms <= 0) {
                v.vibrate(VibrationEffect.createOneShot(12, amp));
            } else {
                v.vibrate(VibrationEffect.createOneShot(ms, amp));
            }
        } catch (Throwable t) {
            // no vibrator permission or service: nothing
        }
    }

    private PopupWindow previewBar;
    private TextView previewText;
    private String previewValue = "";

    private void placePreview() {
        if (previewBar == null || !previewBar.isShowing()) {
            return;
        }
        View decor = getWindow().getDecorView();
        int ime = 0;
        WindowInsets insets = decor.getRootWindowInsets();
        if (insets != null) {
            ime = insets.getInsets(WindowInsets.Type.ime()).bottom;
        }
        previewText.measure(View.MeasureSpec.UNSPECIFIED, View.MeasureSpec.UNSPECIFIED);
        int h = previewText.getMeasuredHeight();
        int gap = (int) TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_DIP, 6, getResources().getDisplayMetrics());
        // above the keyboard when it reports its height, else at the top of the screen
        int y = ime > 0 ? Math.max(gap, decor.getHeight() - ime - h - gap) : gap;
        previewBar.update(0, y, -1, -1);
    }

    private void showPreview() {
        View decor = getWindow().getDecorView();
        if (previewBar == null) {
            previewText = new TextView(this);
            previewText.setTextSize(TypedValue.COMPLEX_UNIT_SP, 18);
            previewText.setTextColor(Color.rgb(28, 36, 56));
            previewText.setSingleLine(true);
            int pad = (int) TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_DIP, 10, getResources().getDisplayMetrics());
            previewText.setPadding(pad * 2, pad, pad * 2, pad);
            GradientDrawable bg = new GradientDrawable();
            bg.setColor(Color.argb(245, 246, 248, 252));
            bg.setCornerRadius(pad * 1.6f);
            bg.setStroke(Math.max(1, pad / 5), Color.rgb(216, 190, 120));
            previewText.setBackground(bg);
            previewText.setMinWidth(decor.getWidth() / 2);
            previewBar = new PopupWindow(previewText, android.view.ViewGroup.LayoutParams.WRAP_CONTENT, android.view.ViewGroup.LayoutParams.WRAP_CONTENT, false);
            previewBar.setTouchable(false);
            previewBar.setFocusable(false);
            previewBar.setClippingEnabled(false);
            previewBar.setInputMethodMode(PopupWindow.INPUT_METHOD_NOT_NEEDED);
        }
        previewText.setText(previewValue + "|");
        if (!previewBar.isShowing()) {
            previewBar.showAtLocation(decor, Gravity.TOP | Gravity.CENTER_HORIZONTAL, 0, 0);
        }
        placePreview();
        // the keyboard slides in: place the bar again once its height is known
        for (int ms : new int[] {150, 400, 800}) {
            decor.postDelayed(new Runnable() {
                @Override
                public void run() {
                    placePreview();
                }
            }, ms);
        }
    }

    private void hidePreview() {
        if (previewBar != null && previewBar.isShowing()) {
            previewBar.dismiss();
        }
    }

    /** The text in the field being typed into (any thread). */
    public void preview(final String text) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                previewValue = text;
                if (previewText != null) {
                    previewText.setText(text + "|");
                    placePreview();
                }
            }
        });
    }

    /** The on-screen keyboard shown or hidden (any thread: done on the UI thread). */
    public void keyboard(final boolean show) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                View decor = getWindow().getDecorView();
                InputMethodManager imm = (InputMethodManager) getSystemService(Context.INPUT_METHOD_SERVICE);
                if (imm == null) {
                    return;
                }
                if (show) {
                    decor.setFocusable(true);
                    decor.setFocusableInTouchMode(true);
                    decor.requestFocus();
                    imm.showSoftInput(decor, InputMethodManager.SHOW_FORCED);
                    showPreview();
                } else {
                    hidePreview();
                    imm.hideSoftInputFromWindow(decor.getWindowToken(), 0);
                    immersive();
                }
            }
        });
    }

    /** The battery: percent (-1 unknown) and BatteryManager's status (2 charging, 5 full, else draining). */
    public int[] battery() {
        int[] out = {-1, 0};
        try {
            BatteryManager bm = (BatteryManager) getSystemService(Context.BATTERY_SERVICE);
            if (bm != null) {
                out[0] = bm.getIntProperty(BatteryManager.BATTERY_PROPERTY_CAPACITY);
                out[1] = bm.getIntProperty(BatteryManager.BATTERY_PROPERTY_STATUS);
            }
        } catch (Throwable t) {
            // unknown
        }
        return out;
    }

    /** Whether the app may read all of shared storage (MANAGE_EXTERNAL_STORAGE granted). */
    public boolean allFiles() {
        return Environment.isExternalStorageManager();
    }

    /** Opens Settings' "All files access" page for PlayRO. */
    public void askAllFiles() {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                try {
                    Intent i = new Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
                            Uri.parse("package:" + getPackageName()));
                    startActivity(i);
                } catch (Throwable t) {
                    // no such page (a stripped-down Android): the app's own folder still works
                }
            }
        });
    }

    /** The game files are missing: a dialog saying where they go, its "Allow access" opening askAllFiles. */
    public void askGameFiles(final String title, final String text, final boolean offerAccess) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                AlertDialog.Builder b = new AlertDialog.Builder(PlayROActivity.this).setTitle(title).setMessage(text);
                if (offerAccess) {
                    b.setPositiveButton("Allow access", new android.content.DialogInterface.OnClickListener() {
                        @Override
                        public void onClick(android.content.DialogInterface d, int which) {
                            askAllFiles();
                        }
                    });
                    b.setNegativeButton("Later", null);
                } else {
                    b.setPositiveButton(android.R.string.ok, null);
                }
                b.show();
            }
        });
    }

    /** The display cutout's safe insets in pixels: left, top, right, bottom (zeros without a cutout). */
    public int[] safeInsets() {
        int[] out = new int[4];
        try {
            View decor = getWindow().getDecorView();
            WindowInsets insets = decor.getRootWindowInsets();
            DisplayCutout cut = insets != null ? insets.getDisplayCutout() : null;
            if (cut != null) {
                out[0] = cut.getSafeInsetLeft();
                out[1] = cut.getSafeInsetTop();
                out[2] = cut.getSafeInsetRight();
                out[3] = cut.getSafeInsetBottom();
            }
        } catch (Throwable t) {
            // before the window is attached: zeros
        }
        return out;
    }
}
