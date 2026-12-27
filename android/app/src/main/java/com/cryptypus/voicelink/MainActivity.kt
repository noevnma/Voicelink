package com.cryptypus.voicelink

import android.Manifest
import android.app.Activity
import android.app.Dialog
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Bitmap
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.ColorDrawable
import android.media.AudioManager
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.Editable
import android.text.InputType
import android.text.TextWatcher
import android.view.Gravity
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.view.Window
import android.view.WindowManager
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.HorizontalScrollView
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import androidx.appcompat.app.AppCompatActivity
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import com.cryptypus.voicelink.engine.LocalNetInfo
import com.cryptypus.voicelink.engine.VlkAudioEngine
import com.cryptypus.voicelink.engine.VlkCamera
import com.cryptypus.voicelink.engine.VlkCrypto
import com.cryptypus.voicelink.engine.VlkDiscovery
import com.cryptypus.voicelink.engine.VlkDsp
import com.cryptypus.voicelink.engine.VlkLocalNet
import com.cryptypus.voicelink.engine.VlkP2pEngine
import com.cryptypus.voicelink.engine.VlkScreenShare
import com.cryptypus.voicelink.engine.VlkService
import com.cryptypus.voicelink.engine.VlkStreamEngine
import com.cryptypus.voicelink.ui.DockActionView
import com.cryptypus.voicelink.ui.DockGlyph
import com.cryptypus.voicelink.ui.MeterBarView
import com.cryptypus.voicelink.ui.VideoStageView
import com.cryptypus.voicelink.ui.VlkPalette
import com.cryptypus.voicelink.ui.VlkThemes
import com.cryptypus.voicelink.ui.addGap
import com.cryptypus.voicelink.ui.addHGap
import com.cryptypus.voicelink.ui.dp
import com.cryptypus.voicelink.ui.makeButton
import com.cryptypus.voicelink.ui.makeCard
import com.cryptypus.voicelink.ui.makeInput
import com.cryptypus.voicelink.ui.makeRow
import com.cryptypus.voicelink.ui.makeSliderRow
import com.cryptypus.voicelink.ui.makeText
import com.cryptypus.voicelink.ui.makeToggleRow
import com.cryptypus.voicelink.ui.roundedBg
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import kotlin.concurrent.thread

class MainActivity : AppCompatActivity() {

    private companion object {
        const val REQ_MEDIA_PROJECTION = 48091
        const val REQ_PERMS_AUDIO = 48092
        const val REQ_PERMS_CAM = 48093
        const val PREFS = "voicelink_prefs"
    }

    private enum class MainTab { SIMPLE, STUDIO, P2P }
    private enum class StudioSection(val label: String) {
        MIXER("Mixer"), FX("Voice FX"), AUDIO("Audio"), NETWORK("Network"), SECURITY("Security"), STATS("Stats")
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private val dspState = VlkDsp.SharedDspState()
    private val prefs by lazy { getSharedPreferences(PREFS, Context.MODE_PRIVATE) }
    private val audioManager by lazy { getSystemService(Context.AUDIO_SERVICE) as AudioManager }

    // Engines
    private lateinit var screenShare: VlkScreenShare
    private lateinit var camera: VlkCamera
    private lateinit var p2pEngine: VlkP2pEngine
    private lateinit var streamEngine: VlkStreamEngine
    private lateinit var discovery: VlkDiscovery

    // Persisted UI settings
    private var darkMode = true
    private var palette: VlkPalette = VlkThemes.OLED_DARK
    private var activeTab = MainTab.P2P
    private var studioSection = StudioSection.STATS
    private var p2pRoleHost = true
    private var p2pDisplayName = "Android"
    private var p2pTargetHost = ""
    private var p2pPort = 48001
    private var p2pSecret = ""
    private var p2pRemember = false
    private var p2pPttMode = false
    private var p2pVadAuto = true
    private var p2pGate = false
    private var p2pHpf = true
    private var p2pAgc = true
    private var p2pPeerVol = 1.0f
    private var p2pMuted = false
    private var p2pDeafened = false
    private var speakerOn = true
    private var selectedHostIdx = 0

    private var streamRoleHost = true
    private var streamTargetHost = "192.168.1.100"
    private var streamPort = 48000
    private var streamSecret = ""
    private var streamRemember = false

    // Live runtime state
    private var localNet = LocalNetInfo(null, emptyList(), emptyList())
    private var discoveredPeers: List<Map<String, Any?>> = emptyList()
    private var bannerLevel: String? = null
    private var bannerMsg: String? = null
    private val eventLog = ArrayDeque<String>()

    private var p2pSnap: Map<String, Any?> = emptyMap()
    private var streamSnap: Map<String, Any?> = emptyMap()
    private var peerScreenSharing = false
    private var selfScreenSharing = false
    private var peerCameraOn = false
    private var selfCameraOn = false
    private var facingFront = true

    private var screenW = 0
    private var screenH = 0
    private var screenFps = 0.0
    private var screenKbps = 0.0
    private var camW = 0
    private var camH = 0
    private var camFps = 0.0
    private var camKbps = 0.0
    private var screenZoom = 1.0f
    private var showP2pSecret = false
    private var showStreamSecret = false

    @Volatile private var lastScreenBmp: Bitmap? = null
    @Volatile private var lastCamBmp: Bitmap? = null
    private var micTestStop: (() -> Unit)? = null
    private var micLoopback = false
    private var previousAudioMode: Int? = null
    private var lastRenderedP2pActive = false

    // View refs for fast live updates (no full layout rebuilds per frame!)
    private lateinit var rootLayout: LinearLayout
    private lateinit var topStatusTv: TextView
    private lateinit var bannerBox: LinearLayout
    private lateinit var bannerTv: TextView
    private lateinit var tabBar: LinearLayout
    private lateinit var bodyContainer: LinearLayout

    // Live P2P view refs
    private var screenCard: LinearLayout? = null
    private var screenMetaTv: TextView? = null
    private var screenZoomTv: TextView? = null
    private var inlineScreenView: VideoStageView? = null
    private var camCard: LinearLayout? = null
    private var camMetaTv: TextView? = null
    private var inlineCamView: VideoStageView? = null
    private var fsDialog: Dialog? = null
    private var fsVideoView: VideoStageView? = null
    private var fsMode: String? = null // "screen" or "cam"
    private var callTitleTv: TextView? = null
    private var callTimerTv: TextView? = null
    private var localTile: LinearLayout? = null
    private var peerTile: LinearLayout? = null
    private var peerNameTv: TextView? = null
    private var peerRttTv: TextView? = null
    private var fpTv: TextView? = null
    private var btnMute: DockActionView? = null
    private var btnDeafen: DockActionView? = null
    private var btnSpeaker: DockActionView? = null
    private var btnCam: DockActionView? = null
    private var btnFlip: DockActionView? = null
    private var btnShare: DockActionView? = null
    private var streamMeterBar: MeterBarView? = null
    private var statsTextTv: TextView? = null
    private var logTextTv: TextView? = null

    private var pendingPermAction: (() -> Unit)? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        loadPrefs()
        palette = if (darkMode) VlkThemes.OLED_DARK else VlkThemes.LIGHT
        localNet = VlkLocalNet.inspect()
        initEngines()
        handleDeepLink(intent)
        buildShell()
        renderContent()
        discovery.start()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handleDeepLink(intent)
        renderContent()
    }

    private fun handleDeepLink(intent: Intent?) {
        val uri = intent?.data ?: return
        if (!uri.scheme.equals("voicelink", ignoreCase = true)) return
        val parsed = VlkLocalNet.parseInvite(uri.toString()) ?: return
        p2pRoleHost = false
        p2pTargetHost = parsed.host
        parsed.port?.let { p2pPort = it }
        activeTab = MainTab.P2P
        showBanner("info", "Loaded invite: ${parsed.host}:$p2pPort")
    }

    private fun loadPrefs() {
        darkMode = prefs.getBoolean("darkMode", true)
        p2pDisplayName = prefs.getString("p2pDisplayName", "Android") ?: "Android"
        p2pTargetHost = prefs.getString("p2pTargetHost", "") ?: ""
        p2pPort = prefs.getInt("p2pPort", 48001)
        p2pRemember = prefs.getBoolean("p2pRemember", false)
        if (p2pRemember) p2pSecret = prefs.getString("p2pSecret", "") ?: ""
        p2pPttMode = prefs.getBoolean("p2pPttMode", false)
        p2pVadAuto = prefs.getBoolean("p2pVadAuto", true)
        p2pGate = prefs.getBoolean("p2pGate", false)
        p2pHpf = prefs.getBoolean("p2pHpf", true)
        p2pAgc = prefs.getBoolean("p2pAgc", true)
        p2pPeerVol = prefs.getFloat("p2pPeerVol", 1.0f)
        streamTargetHost = prefs.getString("streamTargetHost", "192.168.1.100") ?: "192.168.1.100"
        streamPort = prefs.getInt("streamPort", 48000)
        streamRemember = prefs.getBoolean("streamRemember", false)
        if (streamRemember) streamSecret = prefs.getString("streamSecret", "") ?: ""
    }

    private fun savePrefs() {
        prefs.edit().apply {
            putBoolean("darkMode", darkMode)
            putString("p2pDisplayName", p2pDisplayName)
            putString("p2pTargetHost", p2pTargetHost)
            putInt("p2pPort", p2pPort)
            putBoolean("p2pRemember", p2pRemember)
            putString("p2pSecret", if (p2pRemember) p2pSecret else "")
            putBoolean("p2pPttMode", p2pPttMode)
            putBoolean("p2pVadAuto", p2pVadAuto)
            putBoolean("p2pGate", p2pGate)
            putBoolean("p2pHpf", p2pHpf)
            putBoolean("p2pAgc", p2pAgc)
            putFloat("p2pPeerVol", p2pPeerVol)
            putString("streamTargetHost", streamTargetHost)
            putInt("streamPort", streamPort)
            putBoolean("streamRemember", streamRemember)
            putString("streamSecret", if (streamRemember) streamSecret else "")
            apply()
        }
    }

    private fun initEngines() {
        screenShare = VlkScreenShare(
            context = applicationContext,
            onScreenFrame = { ev ->
                val bmp = ev["bitmap"] as? Bitmap ?: return@VlkScreenShare
                lastScreenBmp = bmp
                screenW = (ev["width"] as? Number)?.toInt() ?: bmp.width
                screenH = (ev["height"] as? Number)?.toInt() ?: bmp.height
                screenFps = (ev["fps"] as? Number)?.toDouble() ?: 0.0
                screenKbps = (ev["kbps"] as? Number)?.toDouble() ?: 0.0
                mainHandler.post {
                    if (screenCard?.visibility != View.VISIBLE) screenCard?.visibility = View.VISIBLE
                    screenMetaTv?.text = "${p2pPeerName()} Screen • ${screenW}×${screenH} • ${screenFps.toInt()} FPS"
                    inlineScreenView?.let { v ->
                        val targetH = ((v.width.takeIf { it > 0 } ?: dp(340)) * screenH.toFloat() / screenW.coerceAtLeast(1)).toInt().coerceIn(dp(160), dp(420))
                        val lp = v.layoutParams
                        if (lp != null && kotlin.math.abs(lp.height - targetH) > dp(8)) {
                            lp.height = targetH
                            v.layoutParams = lp
                        }
                        v.setBitmapFrame(bmp)
                    }
                    if (fsMode == "screen") fsVideoView?.setBitmapFrame(bmp)
                }
            },
            onScreenState = { st ->
                val peer = st["peerSharing"] as? Boolean ?: false
                val self = st["selfSharing"] as? Boolean ?: false
                mainHandler.post {
                    peerScreenSharing = peer
                    selfScreenSharing = self
                    if (!peer) {
                        lastScreenBmp = null
                        inlineScreenView?.clearFrame()
                        screenCard?.visibility = View.GONE
                        if (fsMode == "screen") closeFullscreen()
                    }
                    updateDockButtons()
                }
            },
            onBanner = { lvl, msg -> mainHandler.post { showBanner(lvl, msg) } }
        )

        camera = VlkCamera(
            context = applicationContext,
            onCameraFrame = { ev ->
                val bmp = ev["bitmap"] as? Bitmap ?: return@VlkCamera
                lastCamBmp = bmp
                camW = (ev["width"] as? Number)?.toInt() ?: bmp.width
                camH = (ev["height"] as? Number)?.toInt() ?: bmp.height
                camFps = (ev["fps"] as? Number)?.toDouble() ?: 0.0
                camKbps = (ev["kbps"] as? Number)?.toDouble() ?: 0.0
                mainHandler.post {
                    if (camCard?.visibility != View.VISIBLE) camCard?.visibility = View.VISIBLE
                    camMetaTv?.text = "${p2pPeerName()} Camera • ${camW}×${camH} • ${camFps.toInt()} FPS"
                    inlineCamView?.setBitmapFrame(bmp)
                    if (fsMode == "cam") fsVideoView?.setBitmapFrame(bmp)
                }
            },
            onCameraState = { st ->
                val peer = st["peerCameraOn"] as? Boolean ?: false
                val self = st["selfCameraOn"] as? Boolean ?: false
                val front = st["facingFront"] as? Boolean ?: facingFront
                mainHandler.post {
                    peerCameraOn = peer
                    selfCameraOn = self
                    facingFront = front
                    if (!peer) {
                        lastCamBmp = null
                        inlineCamView?.clearFrame()
                        camCard?.visibility = View.GONE
                        if (fsMode == "cam") closeFullscreen()
                    }
                    updateDockButtons()
                }
            },
            onBanner = { lvl, msg -> mainHandler.post { showBanner(lvl, msg) } }
        )

        p2pEngine = VlkP2pEngine(
            context = applicationContext,
            screenShare = screenShare,
            camera = camera,
            onBanner = { lvl, msg -> mainHandler.post { showBanner(lvl, msg) } },
            onSnapshot = { snap ->
                mainHandler.post {
                    p2pSnap = snap
                    val activeNow = (snap["state"] as? String ?: "idle") != "idle"
                    if (activeTab == MainTab.P2P && activeNow != lastRenderedP2pActive) {
                        renderContent()
                    } else {
                        updateLiveTelemetryViews()
                    }
                }
            }
        )

        streamEngine = VlkStreamEngine(
            dspState = dspState,
            onBanner = { lvl, msg -> mainHandler.post { showBanner(lvl, msg) } },
            onSnapshot = { snap ->
                mainHandler.post {
                    streamSnap = snap
                    updateLiveTelemetryViews()
                }
            }
        )

        discovery = VlkDiscovery(applicationContext) { peers ->
            mainHandler.post {
                discoveredPeers = peers
                if (activeTab == MainTab.STUDIO && studioSection == StudioSection.NETWORK) {
                    renderContent()
                }
            }
        }
    }

    private fun p2pState(): String = p2pSnap["state"] as? String ?: "idle"
    private fun p2pPeerName(): String = (p2pSnap["peerName"] as? String)?.takeIf { it.isNotBlank() } ?: "Peer"
    private fun p2pRttMs(): Double = (p2pSnap["rttMs"] as? Number)?.toDouble() ?: 0.0

    private fun showBanner(level: String, message: String) {
        bannerLevel = level
        bannerMsg = message
        val ts = SimpleDateFormat("HH:mm:ss", Locale.US).format(Date())
        eventLog.addFirst("[$ts] $message")
        while (eventLog.size > 60) eventLog.removeLast()
        updateBannerView()
        logTextTv?.text = if (eventLog.isEmpty()) "No events yet." else eventLog.joinToString("\n")
    }

    private fun clearBanner() {
        bannerLevel = null
        bannerMsg = null
        updateBannerView()
    }

    private fun buildShell() {
        val ctrl = WindowInsetsControllerCompat(window, window.decorView)
        ctrl.isAppearanceLightStatusBars = !palette.isDark
        ctrl.isAppearanceLightNavigationBars = !palette.isDark

        rootLayout = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(palette.canvasBg)
        }
        ViewCompat.setOnApplyWindowInsetsListener(rootLayout) { v, insets ->
            val sys = insets.getInsets(WindowInsetsCompat.Type.systemBars())
            v.setPadding(sys.left, sys.top, sys.right, sys.bottom)
            insets
        }

        // Top Bar
        val topBar = makeRow().apply {
            setBackgroundColor(palette.cardBg)
            setPadding(dp(14), dp(10), dp(14), dp(10))
        }
        val logo = ImageView(this).apply {
            setImageResource(R.drawable.voicelink_logo)
            scaleType = ImageView.ScaleType.FIT_CENTER
        }
        topBar.addView(logo, LinearLayout.LayoutParams(dp(34), dp(34)))
        topBar.addHGap(10)
        val titleCol = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        titleCol.addView(makeText("VoiceLink", palette.textPrimary, 16f, bold = true))
        topStatusTv = makeText("• Disconnected", palette.textMuted, 11.5f)
        titleCol.addView(topStatusTv)
        topBar.addView(titleCol, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        topBar.addView(
            makeButton(if (darkMode) "Light" else "Dark", palette.surfaceBg, palette.textPrimary, palette.border, 10, 11, 7, 11.5f) {
                darkMode = !darkMode
                palette = if (darkMode) VlkThemes.OLED_DARK else VlkThemes.LIGHT
                savePrefs()
                buildShell()
                renderContent()
            }
        )
        rootLayout.addView(topBar, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT))

        // Tab Bar
        tabBar = makeRow().apply {
            setBackgroundColor(palette.canvasBg)
            setPadding(dp(12), dp(10), dp(12), dp(6))
        }
        rootLayout.addView(tabBar, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT))
        renderTabBar()

        // Dismissible Banner
        bannerBox = makeRow().apply {
            visibility = View.GONE
            setPadding(dp(12), dp(9), dp(6), dp(9))
        }
        bannerTv = makeText("", palette.textPrimary, 12.2f)
        bannerBox.addView(bannerTv, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        val dismissBtn = TextView(this).apply {
            text = "×"
            textSize = 20f
            typeface = Typeface.DEFAULT_BOLD
            setTextColor(palette.textMuted)
            gravity = Gravity.CENTER
            isClickable = true
            isFocusable = true
            setOnClickListener { clearBanner() }
        }
        bannerBox.addView(dismissBtn, LinearLayout.LayoutParams(dp(40), dp(36)))
        val bLp = LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT).apply {
            setMargins(dp(12), dp(2), dp(12), dp(4))
        }
        rootLayout.addView(bannerBox, bLp)
        updateBannerView()

        // Scrollable body
        val scroll = ScrollView(this).apply {
            isFillViewport = true
            isVerticalScrollBarEnabled = false
        }
        bodyContainer = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(12), dp(6), dp(12), dp(20))
        }
        scroll.addView(bodyContainer, ViewGroup.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))
        rootLayout.addView(scroll, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, 0, 1f))

        setContentView(rootLayout)
    }

    private fun renderTabBar() {
        tabBar.removeAllViews()
        val tabs = listOf(MainTab.SIMPLE to "Simple", MainTab.STUDIO to "Studio", MainTab.P2P to "P2P Call")
        tabs.forEachIndexed { idx, (tab, label) ->
            val sel = activeTab == tab
            val btn = makeButton(
                text = label,
                fill = if (sel) palette.accentSoft else palette.cardBg,
                textColor = if (sel) palette.accent else palette.textMuted,
                strokeColor = if (sel) palette.accent else palette.border,
                radiusDp = 10,
                padHDp = 8,
                padVDp = 9,
                sizeSp = 12.5f
            ) {
                activeTab = tab
                renderTabBar()
                renderContent()
            }
            val lp = LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
            if (idx > 0) lp.marginStart = dp(6)
            tabBar.addView(btn, lp)
        }
    }

    private fun updateBannerView() {
        val msg = bannerMsg
        if (msg.isNullOrBlank()) {
            bannerBox.visibility = View.GONE
            return
        }
        val (bg, stroke) = when (bannerLevel) {
            "success" -> palette.emeraldSoft to palette.emerald
            "warning" -> palette.amberSoft to palette.amber
            "error" -> palette.roseSoft to palette.rose
            else -> palette.accentSoft to palette.accent
        }
        bannerBox.background = roundedBg(bg, 10, stroke, 1)
        bannerTv.text = msg
        bannerTv.setTextColor(palette.textPrimary)
        bannerBox.visibility = View.VISIBLE
    }

    private fun renderContent() {
        // Clear stale references before rebuilding views
        screenCard = null; screenMetaTv = null; screenZoomTv = null; inlineScreenView = null
        camCard = null; camMetaTv = null; inlineCamView = null
        callTitleTv = null; callTimerTv = null; localTile = null; peerTile = null
        peerNameTv = null; peerRttTv = null; fpTv = null
        btnMute = null; btnDeafen = null; btnSpeaker = null; btnCam = null; btnFlip = null; btnShare = null
        streamMeterBar = null; statsTextTv = null; logTextTv = null

        bodyContainer.removeAllViews()
        when (activeTab) {
            MainTab.SIMPLE -> renderSimpleTab()
            MainTab.STUDIO -> renderStudioTab()
            MainTab.P2P -> {
                val activeNow = p2pState() != "idle"
                lastRenderedP2pActive = activeNow
                if (activeNow) renderP2pActive() else renderP2pSetup()
            }
        }
        updateLiveTelemetryViews()
    }

    // -------------------------------------------------------------------------
    // P2P CALL — SETUP
    // -------------------------------------------------------------------------
    private fun renderP2pSetup() {
        localNet = VlkLocalNet.inspect()
        val card = makeCard(palette, 16, 16)
        card.addView(makeText("P2P ENCRYPTED VOICE & VIDEO CALL", palette.textMuted, 11f, bold = true))
        card.addGap(10)

        // Start / Join switcher
        val modeRow = makeRow()
        modeRow.addView(
            makeButton("Start a Call", if (p2pRoleHost) palette.accent else palette.surfaceBg, if (p2pRoleHost) Color.WHITE else palette.textMuted, 0, 10, 8, 10, 13f) {
                p2pRoleHost = true; renderContent()
            },
            LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
        )
        modeRow.addHGap(8)
        modeRow.addView(
            makeButton("Join a Call", if (!p2pRoleHost) palette.accent else palette.surfaceBg, if (!p2pRoleHost) Color.WHITE else palette.textMuted, 0, 10, 8, 10, 13f) {
                p2pRoleHost = false; renderContent()
            },
            LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
        )
        card.addView(modeRow)
        card.addGap(12)

        // Display name
        card.addView(makeText("Display Name", palette.textMuted, 11.5f, bold = true))
        card.addGap(4)
        val nameInput = makeInput(palette, "Android", p2pDisplayName)
        nameInput.addTextChangedListener(simpleWatcher { p2pDisplayName = it; savePrefs() })
        card.addView(nameInput)
        card.addGap(12)

        if (p2pRoleHost) {
            val candidates = mutableListOf<Pair<String, String>>()
            localNet.tailscaleIp?.let { candidates.add("Tailscale" to it) }
            localNet.ipv4.forEachIndexed { i, ip -> candidates.add((if (i == 0) "Wi-Fi / LAN" else "IPv4 #${i + 1}") to ip) }
            localNet.ipv6.take(2).forEachIndexed { i, ip -> candidates.add("IPv6 #${i + 1}" to ip) }
            if (candidates.isEmpty()) candidates.add("Local" to "127.0.0.1")
            val safeIdx = selectedHostIdx.coerceIn(0, candidates.lastIndex)
            val inviteLink = VlkLocalNet.buildInviteLink(candidates[safeIdx].second, p2pPort)

            card.addView(makeText("Shareable Invite Link", palette.textMuted, 11.5f, bold = true))
            card.addGap(6)
            val chipsScroll = HorizontalScrollView(this).apply { isHorizontalScrollBarEnabled = false }
            val chipsRow = makeRow()
            candidates.forEachIndexed { idx, (lbl, ip) ->
                val sel = idx == safeIdx
                chipsRow.addView(
                    makeButton("$lbl: $ip", if (sel) palette.accentSoft else palette.surfaceBg, if (sel) palette.accent else palette.textMuted, if (sel) palette.accent else palette.border, 8, 10, 6, 11f) {
                        selectedHostIdx = idx; renderContent()
                    }
                )
                chipsRow.addHGap(6)
            }
            chipsScroll.addView(chipsRow)
            card.addView(chipsScroll)
            card.addGap(8)

            val invRow = makeRow()
            val invBox = makeText(inviteLink, palette.accent, 12.2f, bold = true, mono = true).apply {
                background = roundedBg(palette.inputBg, 10, palette.border, 1)
                setPadding(dp(12), dp(11), dp(12), dp(11))
            }
            invRow.addView(invBox, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
            invRow.addHGap(8)
            invRow.addView(
                makeButton("Copy", palette.accentSoft, palette.accent, palette.accent, 10, 14, 11, 12.5f) {
                    copyToClipboard("VoiceLink Invite", inviteLink)
                    showBanner("success", "Copied invite link: $inviteLink")
                }
            )
            card.addView(invRow)
            card.addGap(10)

            val portRow = makeRow()
            portRow.addView(makeText("UDP Port", palette.textMuted, 12f, bold = true), LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
            val portInput = makeInput(palette, "48001", p2pPort.toString(), numeric = true).apply {
                gravity = Gravity.CENTER
            }
            portInput.addTextChangedListener(simpleWatcher {
                it.toIntOrNull()?.takeIf { p -> p in 1..65535 }?.let { valid -> p2pPort = valid; savePrefs() }
            })
            portRow.addView(portInput, LinearLayout.LayoutParams(dp(100), LinearLayout.LayoutParams.WRAP_CONTENT))
            card.addView(portRow)
        } else {
            card.addView(makeText("Friend's Invite Link or IP", palette.textMuted, 11.5f, bold = true))
            card.addGap(4)
            val addrRow = makeRow()
            val hostInput = makeInput(palette, "192.168.x.x or Tailscale IP", p2pTargetHost)
            hostInput.addTextChangedListener(simpleWatcher { p2pTargetHost = it.trim(); savePrefs() })
            addrRow.addView(hostInput, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
            addrRow.addHGap(6)
            val portInput = makeInput(palette, "48001", p2pPort.toString(), numeric = true).apply { gravity = Gravity.CENTER }
            portInput.addTextChangedListener(simpleWatcher {
                it.toIntOrNull()?.takeIf { p -> p in 1..65535 }?.let { valid -> p2pPort = valid; savePrefs() }
            })
            addrRow.addView(portInput, LinearLayout.LayoutParams(dp(74), LinearLayout.LayoutParams.WRAP_CONTENT))
            addrRow.addHGap(6)
            addrRow.addView(
                makeButton("Paste", palette.surfaceBg, palette.textPrimary, palette.border, 10, 12, 11, 12f) {
                    val raw = readClipboard()
                    val parsed = VlkLocalNet.parseInvite(raw)
                    if (parsed == null) {
                        showBanner("warning", "Clipboard has no valid voicelink:// link or IP.")
                    } else {
                        p2pTargetHost = parsed.host
                        parsed.port?.let { p2pPort = it }
                        savePrefs()
                        renderContent()
                    }
                }
            )
            card.addView(addrRow)
        }

        card.addGap(12)
        card.addView(makeText("Shared Room Secret Code", palette.textMuted, 11.5f, bold = true))
        card.addGap(4)
        val secretRow = makeRow()
        val secretInput = makeInput(palette, "Enter shared secret code...", p2pSecret, password = !showP2pSecret)
        secretInput.addTextChangedListener(simpleWatcher { p2pSecret = it; savePrefs() })
        secretRow.addView(secretInput, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        secretRow.addHGap(6)
        secretRow.addView(
            makeButton(if (showP2pSecret) "Hide" else "Show", palette.surfaceBg, palette.textMuted, palette.border, 10, 10, 11, 11.5f) {
                showP2pSecret = !showP2pSecret; renderContent()
            }
        )
        secretRow.addHGap(6)
        secretRow.addView(
            makeButton("Gen", palette.emeraldSoft, palette.emerald, palette.emerald, 10, 12, 11, 12f) {
                p2pSecret = generatePassphrase()
                showP2pSecret = true
                savePrefs()
                renderContent()
            }
        )
        card.addView(secretRow)
        card.addGap(8)
        card.addView(
            makeToggleRow(palette, "Remember Passphrase", "Off by default for privacy", p2pRemember) {
                p2pRemember = it; savePrefs()
            }.first
        )
        card.addGap(14)

        card.addView(
            makeButton(
                text = if (p2pRoleHost) "Start Encrypted Call" else "Join Encrypted Call",
                fill = palette.emerald,
                textColor = Color.WHITE,
                radiusDp = 12,
                padHDp = 14,
                padVDp = 14,
                sizeSp = 14.5f
            ) {
                startP2pCallAction()
            }
        )

        bodyContainer.addView(card)
        bodyContainer.addGap(12)

        // Mic Check Card
        val micCard = makeCard(palette, 14, 14)
        micCard.addView(makeText("MIC CHECK", palette.textMuted, 11f, bold = true))
        micCard.addGap(8)
        val mcRow = makeRow()
        val runningMic = micTestStop != null
        mcRow.addView(
            makeButton(if (runningMic) "Stop Mic Test" else "Let's Check Mic", if (runningMic) palette.roseSoft else palette.surfaceBg, if (runningMic) palette.rose else palette.textPrimary, if (runningMic) palette.rose else palette.border, 10, 10, 10, 12.5f) {
                toggleMicTest()
            },
            LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
        )
        mcRow.addHGap(8)
        mcRow.addView(
            makeButton(if (micLoopback) "Loopback: ON" else "Loopback: OFF", if (micLoopback) palette.accentSoft else palette.surfaceBg, if (micLoopback) palette.accent else palette.textMuted, if (micLoopback) palette.accent else palette.border, 10, 10, 10, 12.5f) {
                micLoopback = !micLoopback; renderContent()
            },
            LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
        )
        micCard.addView(mcRow)
        micCard.addGap(8)
        val meter = MeterBarView(this, palette)
        streamMeterBar = meter
        micCard.addView(meter, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, dp(10)))
        bodyContainer.addView(micCard)
    }

    // -------------------------------------------------------------------------
    // P2P CALL — LIVE
    // -------------------------------------------------------------------------
    private fun renderP2pActive() {
        // Call Header
        val hdr = makeCard(palette, 12, 12)
        val hRow = makeRow()
        callTitleTv = makeText("Encrypted Call Live", palette.emerald, 13.5f, bold = true)
        hRow.addView(callTitleTv, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        callTimerTv = makeText("00:00", palette.textMuted, 12.5f, bold = true, mono = true)
        hRow.addView(callTimerTv)
        hdr.addView(hRow)
        bodyContainer.addView(hdr)
        bodyContainer.addGap(10)

        // Screen Share Stage (DIRECT IN-MEMORY BITMAP — ZERO FRESCO, ZERO FLICKER!)
        val sCard = makeCard(palette, 0, 14).apply {
            background = roundedBg(Color.BLACK, 14, palette.emerald, 2)
            visibility = if (peerScreenSharing || lastScreenBmp != null) View.VISIBLE else View.GONE
            clipToOutline = true
        }
        val sHdr = makeRow().apply {
            setBackgroundColor(Color.parseColor("#E6111114"))
            setPadding(dp(10), dp(7), dp(8), dp(7))
        }
        screenMetaTv = makeText("${p2pPeerName()} Screen • ${screenW}×${screenH}", Color.WHITE, 11.2f, bold = true, mono = true)
        sHdr.addView(screenMetaTv, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        screenZoomTv = makeButton("${String.format(Locale.US, "%.1f", screenZoom)}×", Color.parseColor("#2AFFFFFF"), Color.WHITE, 0, 6, 8, 5, 11f) {
            screenZoom = if (screenZoom >= 3f) 1f else screenZoom + 0.5f
            inlineScreenView?.zoom = screenZoom
            if (fsMode == "screen") fsVideoView?.zoom = screenZoom
            screenZoomTv?.text = "${String.format(Locale.US, "%.1f", screenZoom)}×"
        }
        sHdr.addView(screenZoomTv)
        sHdr.addHGap(6)
        sHdr.addView(
            makeButton("Full", Color.parseColor("#2AFFFFFF"), Color.WHITE, 0, 6, 8, 5, 11f) {
                openFullscreen("screen")
            }
        )
        sCard.addView(sHdr)
        val sView = VideoStageView(this).apply {
            zoom = screenZoom
            lastScreenBmp?.let { setBitmapFrame(it) }
        }
        inlineScreenView = sView
        sCard.addView(sView, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, dp(220)))
        screenCard = sCard
        bodyContainer.addView(sCard)
        bodyContainer.addGap(10)

        // Peer Camera Stage (DIRECT IN-MEMORY BITMAP!)
        val cCard = makeCard(palette, 0, 14).apply {
            background = roundedBg(Color.BLACK, 14, palette.accent, 2)
            visibility = if (peerCameraOn || lastCamBmp != null) View.VISIBLE else View.GONE
            clipToOutline = true
        }
        val cHdr = makeRow().apply {
            setBackgroundColor(Color.parseColor("#E6111114"))
            setPadding(dp(10), dp(7), dp(8), dp(7))
        }
        camMetaTv = makeText("${p2pPeerName()} Camera • ${camW}×${camH}", Color.WHITE, 11.2f, bold = true, mono = true)
        cHdr.addView(camMetaTv, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        cHdr.addView(
            makeButton("Full", Color.parseColor("#2AFFFFFF"), Color.WHITE, 0, 6, 8, 5, 11f) {
                openFullscreen("cam")
            }
        )
        cCard.addView(cHdr)
        val cView = VideoStageView(this).apply {
            lastCamBmp?.let { setBitmapFrame(it) }
        }
        inlineCamView = cView
        cCard.addView(cView, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, dp(210)))
        camCard = cCard
        bodyContainer.addView(cCard)
        bodyContainer.addGap(10)

        // Tiles Row
        val tiles = makeRow()
        val lTile = makeCard(palette, 14, 14).apply { gravity = Gravity.CENTER }
        lTile.addView(makeAvatar(p2pDisplayName.firstOrNull()?.uppercaseChar()?.toString() ?: "A", palette.accentSoft, palette.accent))
        lTile.addGap(6)
        lTile.addView(makeText("$p2pDisplayName (You)", palette.textPrimary, 12.5f, bold = true))
        localTile = lTile
        tiles.addView(lTile, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        tiles.addHGap(10)

        val rTile = makeCard(palette, 14, 14).apply { gravity = Gravity.CENTER }
        rTile.addView(makeAvatar(p2pPeerName().firstOrNull()?.uppercaseChar()?.toString() ?: "P", palette.emeraldSoft, palette.emerald))
        rTile.addGap(6)
        peerNameTv = makeText(p2pPeerName(), palette.textPrimary, 12.5f, bold = true)
        rTile.addView(peerNameTv)
        peerRttTv = makeText("${p2pRttMs().toInt()} ms", palette.emerald, 11.5f, bold = true, mono = true)
        rTile.addView(peerRttTv)
        peerTile = rTile
        tiles.addView(rTile, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        bodyContainer.addView(tiles)
        bodyContainer.addGap(10)

        // Fingerprint pill
        fpTv = makeText("Key: --", palette.emerald, 11.5f, bold = true, mono = true).apply {
            gravity = Gravity.CENTER
            background = roundedBg(palette.surfaceBg, 10, palette.border, 1)
            setPadding(dp(10), dp(8), dp(10), dp(8))
        }
        bodyContainer.addView(fpTv, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT))
        bodyContainer.addGap(10)

        // Control Dock — crisp circular vector icons + single-line labels (never wraps!)
        val dock = makeCard(palette, 8, 18)
        val dRow = makeRow(Gravity.CENTER)
        btnMute = DockActionView(this, "Mute") {
            p2pMuted = !p2pMuted
            p2pEngine.muted = p2pMuted
            updateDockButtons()
        }
        btnDeafen = DockActionView(this, "Deafen") {
            p2pDeafened = !p2pDeafened
            p2pEngine.deafened = p2pDeafened
            updateDockButtons()
        }
        btnSpeaker = DockActionView(this, "Speaker") {
            speakerOn = !speakerOn
            applySpeakerRouting(speakerOn)
            updateDockButtons()
        }
        btnCam = DockActionView(this, "Cam") { toggleCameraAction() }
        btnFlip = DockActionView(this, "Flip") { camera.flipCamera() }
        btnShare = DockActionView(this, "Share") { toggleScreenShareAction() }
        val btnEnd = DockActionView(this, "End") { stopP2pCallAction() }.apply {
            applyStyle(DockGlyph.END_CALL, "End", palette.rose, 0, Color.WHITE, palette.rose)
        }
        listOf(btnMute!!, btnDeafen!!, btnSpeaker!!, btnCam!!, btnFlip!!, btnShare!!, btnEnd).forEach { v ->
            dRow.addView(v, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        }
        dock.addView(dRow)
        bodyContainer.addView(dock)
        updateDockButtons()
        bodyContainer.addGap(10)

        // PTT hold pad
        if (p2pPttMode) {
            val ptt = makeButton("HOLD TO TALK", palette.cardBg, palette.textPrimary, palette.border, 12, 16, 18, 14f) {}
            ptt.setOnTouchListener { v, ev ->
                when (ev.actionMasked) {
                    MotionEvent.ACTION_DOWN -> {
                        p2pEngine.pttPressed = true
                        (v as TextView).text = "TRANSMITTING..."
                        v.background = roundedBg(palette.emeraldSoft, 12, palette.emerald, 2)
                        v.setTextColor(palette.emerald)
                        true
                    }
                    MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                        p2pEngine.pttPressed = false
                        (v as TextView).text = "HOLD TO TALK"
                        v.background = roundedBg(palette.cardBg, 12, palette.border, 1)
                        v.setTextColor(palette.textPrimary)
                        true
                    }
                    else -> false
                }
            }
            bodyContainer.addView(ptt)
            bodyContainer.addGap(10)
        }

        // Voice & Sensitivity card
        val vsCard = makeCard(palette, 14, 14)
        vsCard.addView(makeText("VOICE & SENSITIVITY", palette.textMuted, 11f, bold = true))
        vsCard.addGap(8)
        vsCard.addView(makeSliderRow(palette, "Friend Volume", 200, (p2pPeerVol * 100).toInt(), { "$it%" }) {
            p2pPeerVol = it / 100f; p2pEngine.peerVolume = p2pPeerVol; savePrefs()
        }.first)
        vsCard.addGap(6)
        vsCard.addView(makeToggleRow(palette, "Push-to-Talk Mode", null, p2pPttMode) {
            p2pPttMode = it; p2pEngine.pttMode = it; savePrefs(); renderContent()
        }.first)
        vsCard.addGap(6)
        vsCard.addView(makeToggleRow(palette, "Noise Gate", null, p2pGate) {
            p2pGate = it; p2pEngine.gateEnabled = it; savePrefs()
        }.first)
        vsCard.addGap(6)
        vsCard.addView(makeToggleRow(palette, "Reduce Rumble (80 Hz HPF)", null, p2pHpf) {
            p2pHpf = it; p2pEngine.hpfEnabled = it; savePrefs()
        }.first)
        vsCard.addGap(6)
        vsCard.addView(makeToggleRow(palette, "Auto-Level & Limiter", null, p2pAgc) {
            p2pAgc = it; p2pEngine.agcLimiterEnabled = it; savePrefs()
        }.first)
        bodyContainer.addView(vsCard)
    }

    private fun makeAvatar(letter: String, bg: Int, fg: Int): TextView = TextView(this).apply {
        text = letter
        textSize = 20f
        typeface = Typeface.DEFAULT_BOLD
        setTextColor(fg)
        gravity = Gravity.CENTER
        background = roundedBg(bg, 26)
        layoutParams = LinearLayout.LayoutParams(dp(48), dp(48))
    }

    private fun updateDockButtons() {
        btnMute?.applyStyle(
            glyph = if (p2pMuted) DockGlyph.MIC_OFF else DockGlyph.MIC,
            label = if (p2pMuted) "Muted" else "Mute",
            circleFill = if (p2pMuted) palette.roseSoft else palette.surfaceBg,
            circleStroke = if (p2pMuted) palette.rose else palette.border,
            iconTint = if (p2pMuted) palette.rose else palette.textPrimary,
            captionColor = if (p2pMuted) palette.rose else palette.textMuted
        )
        btnDeafen?.applyStyle(
            glyph = if (p2pDeafened) DockGlyph.HEADPHONES_OFF else DockGlyph.HEADPHONES,
            label = if (p2pDeafened) "Deaf" else "Deafen",
            circleFill = if (p2pDeafened) palette.roseSoft else palette.surfaceBg,
            circleStroke = if (p2pDeafened) palette.rose else palette.border,
            iconTint = if (p2pDeafened) palette.rose else palette.textPrimary,
            captionColor = if (p2pDeafened) palette.rose else palette.textMuted
        )
        btnSpeaker?.applyStyle(
            glyph = DockGlyph.SPEAKER,
            label = "Speaker",
            circleFill = if (speakerOn) palette.accentSoft else palette.surfaceBg,
            circleStroke = if (speakerOn) palette.accent else palette.border,
            iconTint = if (speakerOn) palette.accent else palette.textMuted,
            captionColor = if (speakerOn) palette.accent else palette.textMuted
        )
        btnCam?.applyStyle(
            glyph = if (selfCameraOn) DockGlyph.CAM else DockGlyph.CAM_OFF,
            label = "Cam",
            circleFill = if (selfCameraOn) palette.accent else palette.surfaceBg,
            circleStroke = if (selfCameraOn) palette.accent else palette.border,
            iconTint = if (selfCameraOn) Color.WHITE else palette.textPrimary,
            captionColor = if (selfCameraOn) palette.accent else palette.textMuted
        )
        btnFlip?.applyStyle(
            glyph = DockGlyph.FLIP,
            label = "Flip",
            circleFill = palette.surfaceBg,
            circleStroke = palette.border,
            iconTint = if (selfCameraOn) palette.textPrimary else palette.textMuted,
            captionColor = palette.textMuted
        )
        btnShare?.applyStyle(
            glyph = if (selfScreenSharing) DockGlyph.STOP_SHARE else DockGlyph.SHARE,
            label = if (selfScreenSharing) "Stop" else "Share",
            circleFill = if (selfScreenSharing) palette.emerald else palette.surfaceBg,
            circleStroke = if (selfScreenSharing) palette.emerald else palette.border,
            iconTint = if (selfScreenSharing) Color.WHITE else palette.textPrimary,
            captionColor = if (selfScreenSharing) palette.emerald else palette.textMuted
        )
    }

    // Rock-solid native Android Fullscreen Dialog — Close button can NEVER be swallowed by video layer!
    private fun openFullscreen(mode: String) {
        closeFullscreen()
        fsMode = mode
        val dlg = Dialog(this, android.R.style.Theme_Black_NoTitleBar_Fullscreen)
        dlg.requestWindowFeature(Window.FEATURE_NO_TITLE)
        dlg.window?.apply {
            setBackgroundDrawable(ColorDrawable(Color.BLACK))
            addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        }

        val frame = FrameLayout(this).apply { setBackgroundColor(Color.BLACK) }
        val video = VideoStageView(this).apply {
            zoom = if (mode == "screen") screenZoom else 1f
            val bmp = if (mode == "screen") lastScreenBmp else lastCamBmp
            if (bmp != null) setBitmapFrame(bmp)
        }
        fsVideoView = video
        frame.addView(video, FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT))

        val closeBtn = makeButton("×  Close", Color.parseColor("#D9111114"), Color.WHITE, palette.border, 22, 16, 10, 13f) {
            closeFullscreen()
        }
        val closeLp = FrameLayout.LayoutParams(FrameLayout.LayoutParams.WRAP_CONTENT, FrameLayout.LayoutParams.WRAP_CONTENT, Gravity.TOP or Gravity.END).apply {
            topMargin = dp(42)
            marginEnd = dp(16)
        }
        ViewCompat.setOnApplyWindowInsetsListener(frame) { _, insets ->
            val sys = insets.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout())
            closeLp.topMargin = sys.top.coerceAtLeast(dp(16)) + dp(12)
            closeLp.marginEnd = sys.right + dp(16)
            closeBtn.layoutParams = closeLp
            insets
        }
        frame.addView(closeBtn, closeLp)
        dlg.setContentView(frame)
        dlg.setOnDismissListener { fsMode = null; fsVideoView = null; fsDialog = null }
        fsDialog = dlg
        dlg.show()
    }

    private fun closeFullscreen() {
        fsDialog?.dismiss()
        fsDialog = null
        fsVideoView = null
        fsMode = null
    }

    // -------------------------------------------------------------------------
    // SIMPLE TAB (Encrypted Stream Host/Client)
    // -------------------------------------------------------------------------
    private fun renderSimpleTab() {
        val card = makeCard(palette, 16, 16)
        card.addView(makeText("ENCRYPTED AUDIO STREAM", palette.textMuted, 11f, bold = true))
        card.addGap(10)
        val running = (streamSnap["running"] as? Boolean) ?: false

        val mRow = makeRow()
        mRow.addView(
            makeButton("Send Mic → PC", if (streamRoleHost) palette.accent else palette.surfaceBg, if (streamRoleHost) Color.WHITE else palette.textMuted, 0, 10, 8, 10, 12.5f) {
                streamRoleHost = true; renderContent()
            },
            LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
        )
        mRow.addHGap(8)
        mRow.addView(
            makeButton("Listen ← PC", if (!streamRoleHost) palette.accent else palette.surfaceBg, if (!streamRoleHost) Color.WHITE else palette.textMuted, 0, 10, 8, 10, 12.5f) {
                streamRoleHost = false; renderContent()
            },
            LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
        )
        card.addView(mRow)
        card.addGap(12)

        card.addView(makeText("PC Address & UDP Port", palette.textMuted, 11.5f, bold = true))
        card.addGap(4)
        val aRow = makeRow()
        val hostIn = makeInput(palette, "192.168.1.100", streamTargetHost)
        hostIn.addTextChangedListener(simpleWatcher { streamTargetHost = it.trim(); savePrefs() })
        aRow.addView(hostIn, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        aRow.addHGap(6)
        val pIn = makeInput(palette, "48000", streamPort.toString(), numeric = true).apply { gravity = Gravity.CENTER }
        pIn.addTextChangedListener(simpleWatcher { it.toIntOrNull()?.takeIf { p -> p in 1..65535 }?.let { streamPort = it; savePrefs() } })
        aRow.addView(pIn, LinearLayout.LayoutParams(dp(80), LinearLayout.LayoutParams.WRAP_CONTENT))
        card.addView(aRow)
        card.addGap(10)

        card.addView(makeText("Stream Passphrase", palette.textMuted, 11.5f, bold = true))
        card.addGap(4)
        val pwRow = makeRow()
        val pwIn = makeInput(palette, "Shared passphrase...", streamSecret, password = !showStreamSecret)
        pwIn.addTextChangedListener(simpleWatcher { streamSecret = it; savePrefs() })
        pwRow.addView(pwIn, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        pwRow.addHGap(6)
        pwRow.addView(makeButton(if (showStreamSecret) "Hide" else "Show", palette.surfaceBg, palette.textMuted, palette.border, 10, 10, 11, 11.5f) {
            showStreamSecret = !showStreamSecret; renderContent()
        })
        pwRow.addHGap(6)
        pwRow.addView(makeButton("Gen", palette.emeraldSoft, palette.emerald, palette.emerald, 10, 12, 11, 12f) {
            streamSecret = generatePassphrase(); showStreamSecret = true; savePrefs(); renderContent()
        })
        card.addView(pwRow)
        card.addGap(8)
        card.addView(makeToggleRow(palette, "Remember Passphrase", null, streamRemember) { streamRemember = it; savePrefs() }.first)
        card.addGap(14)

        card.addView(
            makeButton(
                if (running) "Stop Encrypted Stream" else "Start Encrypted Stream",
                if (running) palette.rose else palette.accent,
                Color.WHITE, 0, 12, 14, 14, 14.5f
            ) {
                if (running) {
                    streamEngine.stop()
                    VlkService.stop(this)
                    renderContent()
                } else {
                    ensureMicAndRun {
                        if (streamSecret.trim().length < 4) {
                            showBanner("error", "Enter a stream passphrase (at least 4 characters).")
                            return@ensureMicAndRun
                        }
                        VlkService.start(this, "Encrypted audio stream active", withProjection = false)
                        streamEngine.start(
                            mode = if (streamRoleHost) "host" else "client",
                            targetHost = streamTargetHost,
                            port = streamPort,
                            password = streamSecret,
                            ipPreference = "auto",
                            sampleRate = 48000,
                            stereo = false,
                            frameSamples = 480,
                            codec = "pcm16",
                            jitterTarget = 3,
                            monitorEnabled = false
                        )
                        renderContent()
                    }
                }
            }
        )
        bodyContainer.addView(card)
    }

    // -------------------------------------------------------------------------
    // STUDIO TAB
    // -------------------------------------------------------------------------
    private fun renderStudioTab() {
        val railScroll = HorizontalScrollView(this).apply { isHorizontalScrollBarEnabled = false }
        val rail = makeRow()
        StudioSection.values().forEach { sec ->
            val sel = sec == studioSection
            rail.addView(
                makeButton(sec.label, if (sel) palette.accentSoft else palette.cardBg, if (sel) palette.accent else palette.textMuted, if (sel) palette.accent else palette.border, 10, 12, 8, 12f) {
                    studioSection = sec; renderContent()
                }
            )
            rail.addHGap(6)
        }
        railScroll.addView(rail)
        bodyContainer.addView(railScroll)
        bodyContainer.addGap(10)

        when (studioSection) {
            StudioSection.MIXER -> {
                val c = makeCard(palette, 14, 14)
                c.addView(makeText("MIXER & GAIN", palette.textMuted, 11f, bold = true))
                c.addGap(10)
                c.addView(makeSliderRow(palette, "Input Gain", 200, (dspState.inputGain * 100).toInt(), { "$it%" }) { dspState.inputGain = it / 100f }.first)
                c.addGap(8)
                c.addView(makeSliderRow(palette, "Output Gain", 200, (dspState.outputGain * 100).toInt(), { "$it%" }) { dspState.outputGain = it / 100f }.first)
                c.addGap(8)
                c.addView(makeToggleRow(palette, "Master Mute", "Silence outgoing stream audio", dspState.muted.get()) { dspState.muted.set(it) }.first)
                bodyContainer.addView(c)
            }
            StudioSection.FX -> {
                val c = makeCard(palette, 14, 14)
                c.addView(makeText("STUDIO VOICE FX", palette.textMuted, 11f, bold = true))
                c.addGap(10)
                c.addView(makeToggleRow(palette, "80 Hz High-Pass Filter", "Removes desk rumble & AC hum", dspState.hpfEnabled) { dspState.hpfEnabled = it }.first)
                c.addGap(8)
                c.addView(makeToggleRow(palette, "Noise Gate", "Mutes quiet background noise", dspState.gateEnabled) { dspState.gateEnabled = it }.first)
                c.addGap(8)
                c.addView(makeToggleRow(palette, "Compressor", "Levels loud and soft speech", dspState.compEnabled) { dspState.compEnabled = it }.first)
                c.addGap(8)
                c.addView(makeToggleRow(palette, "Soft Limiter", "Prevents clipping & distortion", dspState.limiterEnabled) { dspState.limiterEnabled = it }.first)
                bodyContainer.addView(c)
            }
            StudioSection.AUDIO -> {
                val c = makeCard(palette, 14, 14)
                c.addView(makeText("AUDIO ROUTING", palette.textMuted, 11f, bold = true))
                c.addGap(10)
                c.addView(makeToggleRow(palette, "Speakerphone Output", "Route call audio to loudspeaker", speakerOn) {
                    speakerOn = it; applySpeakerRouting(it)
                }.first)
                bodyContainer.addView(c)
            }
            StudioSection.NETWORK -> {
                localNet = VlkLocalNet.inspect()
                val c = makeCard(palette, 14, 14)
                c.addView(makeText("LOCAL ADDRESSES & mDNS PEERS", palette.textMuted, 11f, bold = true))
                c.addGap(8)
                val info = buildString {
                    localNet.tailscaleIp?.let { append("Tailscale: $it\n") }
                    localNet.ipv4.forEach { append("IPv4: $it\n") }
                    localNet.ipv6.take(2).forEach { append("IPv6: $it\n") }
                }.ifBlank { "No active non-loopback interfaces detected." }
                c.addView(makeText(info.trim(), palette.textPrimary, 12.2f, mono = true))
                c.addGap(10)
                c.addView(makeText("DISCOVERED VOICELINK PEERS (${discoveredPeers.size})", palette.textMuted, 11f, bold = true))
                c.addGap(6)
                if (discoveredPeers.isEmpty()) {
                    c.addView(makeText("Searching _voicelink._udp.local ...", palette.textMuted, 12f))
                } else {
                    discoveredPeers.forEach { peer ->
                        val name = peer["name"] as? String ?: "Peer"
                        val addr = peer["address"] as? String ?: return@forEach
                        val port = (peer["port"] as? Number)?.toInt() ?: 48001
                        c.addView(
                            makeButton("$name • $addr:$port", palette.surfaceBg, palette.accent, palette.border, 10, 12, 9, 12f) {
                                p2pRoleHost = false; p2pTargetHost = addr; p2pPort = port; activeTab = MainTab.P2P
                                renderTabBar(); renderContent()
                            }
                        )
                        c.addGap(6)
                    }
                }
                bodyContainer.addView(c)
            }
            StudioSection.SECURITY -> {
                val c = makeCard(palette, 14, 14)
                c.addView(makeText("CRYPTOGRAPHY & HARDENING", palette.textMuted, 11f, bold = true))
                c.addGap(8)
                c.addView(
                    makeText(
                        "• AEAD: ChaCha20-Poly1305 (RFC 8439)\n" +
                            "• Key Exchange: X25519 PFS (RFC 7748)\n" +
                            "• KDF: Argon2id per-session subkeys\n" +
                            "• Video/Cam: Domain-separated subkeys (0x16 / 0x18)\n" +
                            "• Android Backup: Disabled (allowBackup=false)",
                        palette.textPrimary, 12.2f, mono = true
                    )
                )
                bodyContainer.addView(c)
            }
            StudioSection.STATS -> {
                val c = makeCard(palette, 14, 14)
                c.addView(makeText("LIVE TELEMETRY", palette.textMuted, 11f, bold = true))
                c.addGap(8)
                statsTextTv = makeText("", palette.textPrimary, 12.5f, mono = true)
                c.addView(statsTextTv)
                bodyContainer.addView(c)
                bodyContainer.addGap(10)

                val lc = makeCard(palette, 14, 14)
                val lHdr = makeRow()
                lHdr.addView(makeText("EVENT & SECURITY LOG", palette.textMuted, 11f, bold = true), LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
                lHdr.addView(makeButton("CLEAR", palette.surfaceBg, palette.textMuted, palette.border, 8, 10, 5, 10.5f) {
                    eventLog.clear(); logTextTv?.text = "No events yet."
                })
                lc.addView(lHdr)
                lc.addGap(8)
                logTextTv = makeText(if (eventLog.isEmpty()) "No events yet." else eventLog.joinToString("\n"), palette.textPrimary, 11.5f, mono = true)
                lc.addView(logTextTv)
                bodyContainer.addView(lc)
            }
        }
    }

    private fun updateLiveTelemetryViews() {
        val state = p2pState()
        val sRunning = (streamSnap["running"] as? Boolean) ?: false
        topStatusTv.text = when {
            state == "in_call" -> "• P2P Call Live • ${p2pRttMs().toInt()} ms"
            state == "listening" -> "• Listening (UDP:$p2pPort)"
            state != "idle" -> "• Connecting..."
            sRunning -> "• Streaming (E2EE)"
            else -> "• Disconnected"
        }
        topStatusTv.setTextColor(
            when {
                state == "in_call" || sRunning -> palette.emerald
                state != "idle" -> palette.amber
                else -> palette.textMuted
            }
        )

        if (activeTab == MainTab.P2P && state != "idle") {
            callTitleTv?.text = when (state) {
                "in_call" -> "Encrypted Call Live"
                "listening" -> "Waiting for Friend..."
                else -> "Connecting..."
            }
            val secs = (p2pSnap["connectedSeconds"] as? Number)?.toLong() ?: 0L
            callTimerTv?.text = if (state == "in_call") String.format(Locale.US, "%02d:%02d", secs / 60, secs % 60) else "UDP:$p2pPort"
            peerNameTv?.text = if (state == "in_call") p2pPeerName() else "Waiting..."
            peerRttTv?.text = "${p2pRttMs().toInt()} ms"
            val fp = p2pSnap["fingerprint"] as? String
            val pfs = p2pSnap["pfsActive"] as? Boolean ?: false
            fpTv?.text = if (!fp.isNullOrBlank()) "Key: $fp${if (pfs) " • X25519 PFS" else ""}" else "Negotiating E2EE..."

            val localSpk = (p2pSnap["localSpeaking"] as? Boolean ?: false) && !p2pMuted
            val peerSpk = (p2pSnap["peerSpeaking"] as? Boolean ?: false) && !(p2pSnap["peerMuted"] as? Boolean ?: false)
            localTile?.background = roundedBg(palette.cardBg, 14, if (localSpk) palette.emerald else palette.border, if (localSpk) 2 else 1)
            peerTile?.background = roundedBg(palette.cardBg, 14, if (peerSpk) palette.emerald else palette.border, if (peerSpk) 2 else 1)
        }

        statsTextTv?.let { tv ->
            val src = if (state != "idle") p2pSnap else streamSnap
            val sent = (src["packetsSent"] as? Number)?.toLong() ?: 0L
            val recv = (src["packetsReceived"] as? Number)?.toLong() ?: 0L
            val lost = (src["packetsLost"] as? Number)?.toLong() ?: 0L
            val replay = (src["replayRejected"] as? Number)?.toLong() ?: 0L
            val authFail = (src["authFailures"] as? Number)?.toLong() ?: 0L
            val underruns = (src["underruns"] as? Number)?.toLong() ?: 0L
            val rtt = (src["rttMs"] as? Number)?.toDouble() ?: 0.0
            val kbps = (src["bitrateKbps"] as? Number)?.toDouble() ?: 0.0
            tv.text = String.format(
                Locale.US,
                "Source          : %s\n" +
                    "Packets Sent    : %,d\n" +
                    "Packets Received: %,d\n" +
                    "Packets Lost    : %,d\n" +
                    "Replay Rejected : %,d\n" +
                    "Auth Failures   : %,d\n" +
                    "Underruns       : %,d\n" +
                    "Round-Trip (RTT): %.1f ms\n" +
                    "Audio Bitrate   : %.1f kbps\n" +
                    "Screen RX       : %dx%d @ %.0f FPS (%.0f kbps)\n" +
                    "Camera RX       : %dx%d @ %.0f FPS (%.0f kbps)",
                if (state != "idle") "P2P Call ($state)" else "Stream",
                sent, recv, lost, replay, authFail, underruns, rtt, kbps,
                screenW, screenH, screenFps, screenKbps,
                camW, camH, camFps, camKbps
            )
        }
    }

    // -------------------------------------------------------------------------
    // ACTIONS & PERMISSIONS
    // -------------------------------------------------------------------------
    private fun startP2pCallAction() {
        ensureMicAndRun {
            if (p2pSecret.trim().length < 4) {
                showBanner("error", "Enter a shared Room Secret Code (at least 4 characters).")
                return@ensureMicAndRun
            }
            if (!p2pRoleHost && p2pTargetHost.trim().isEmpty()) {
                showBanner("error", "Enter your friend's IP or paste an invite link.")
                return@ensureMicAndRun
            }
            stopMicTest()
            if (previousAudioMode == null) previousAudioMode = audioManager.mode
            applySpeakerRouting(speakerOn)
            VlkService.start(this, "Encrypted P2P call active", withProjection = false)
            p2pEngine.muted = p2pMuted
            p2pEngine.deafened = p2pDeafened
            p2pEngine.pttMode = p2pPttMode
            p2pEngine.vadAuto = p2pVadAuto
            p2pEngine.hpfEnabled = p2pHpf
            p2pEngine.gateEnabled = p2pGate
            p2pEngine.agcLimiterEnabled = p2pAgc
            p2pEngine.peerVolume = p2pPeerVol
            p2pEngine.start(
                role = if (p2pRoleHost) "host" else "join",
                displayName = p2pDisplayName.ifBlank { "Android" },
                targetHost = p2pTargetHost,
                port = p2pPort,
                passphrase = p2pSecret,
                ipPref = "auto"
            )
            renderContent()
        }
    }

    private fun stopP2pCallAction() {
        closeFullscreen()
        screenShare.stopCapture(sendStop = true)
        camera.stopCamera(sendStop = true)
        p2pEngine.stop()
        VlkService.stop(this)
        previousAudioMode?.let { try { audioManager.mode = it } catch (_: Exception) {} }
        previousAudioMode = null
        lastScreenBmp = null
        lastCamBmp = null
        peerScreenSharing = false
        selfScreenSharing = false
        peerCameraOn = false
        selfCameraOn = false
        renderContent()
    }

    private fun toggleScreenShareAction() {
        if (selfScreenSharing) {
            screenShare.stopCapture(sendStop = true)
            selfScreenSharing = false
            updateDockButtons()
            return
        }
        if (!p2pEngine.isRunning()) {
            showBanner("warning", "Start or join a P2P call first.")
            return
        }
        val mpm = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
        @Suppress("DEPRECATION")
        startActivityForResult(mpm.createScreenCaptureIntent(), REQ_MEDIA_PROJECTION)
    }

    private fun toggleCameraAction() {
        if (selfCameraOn) {
            camera.stopCamera(sendStop = true)
            selfCameraOn = false
            updateDockButtons()
            return
        }
        if (!p2pEngine.isRunning()) {
            showBanner("warning", "Start or join a P2P call first.")
            return
        }
        if (ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) {
            pendingPermAction = { camera.startCamera(facingFront) }
            ActivityCompat.requestPermissions(this, arrayOf(Manifest.permission.CAMERA), REQ_PERMS_CAM)
            return
        }
        camera.startCamera(facingFront)
    }

    private fun ensureMicAndRun(action: () -> Unit) {
        val perms = mutableListOf<String>()
        if (ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
            perms.add(Manifest.permission.RECORD_AUDIO)
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            perms.add(Manifest.permission.POST_NOTIFICATIONS)
        }
        if (perms.isNotEmpty()) {
            pendingPermAction = action
            ActivityCompat.requestPermissions(this, perms.toTypedArray(), REQ_PERMS_AUDIO)
        } else {
            action()
        }
    }

    @Deprecated("Deprecated in Java")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode == REQ_MEDIA_PROJECTION) {
            if (resultCode == Activity.RESULT_OK && data != null) {
                thread(name = "vlk-mp-start", isDaemon = true) {
                    val ok = screenShare.startCapture(resultCode, data, maxHeight = 720, targetFps = 20)
                    mainHandler.post {
                        if (!ok) showBanner("warning", "Screen share could not start.")
                        updateDockButtons()
                    }
                }
            } else {
                showBanner("warning", "Screen share permission was cancelled.")
            }
        }
    }

    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<out String>, grantResults: IntArray) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        val act = pendingPermAction
        pendingPermAction = null
        if (requestCode == REQ_PERMS_AUDIO) {
            if (ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED) {
                act?.invoke()
            } else {
                showBanner("error", "Microphone permission is required for encrypted calls.")
            }
        } else if (requestCode == REQ_PERMS_CAM) {
            if (ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) {
                act?.invoke()
            } else {
                showBanner("error", "Camera permission is required to share video.")
            }
        }
    }

    private fun toggleMicTest() {
        if (micTestStop != null) {
            stopMicTest(); renderContent(); return
        }
        ensureMicAndRun {
            val stopFlag = java.util.concurrent.atomic.AtomicBoolean(false)
            val t = thread(name = "vlk-mic-test", isDaemon = true) {
                val rec = VlkAudioEngine.createRecorder(48000, 1, 480, voiceComm = false) ?: run {
                    mainHandler.post { showBanner("error", "Could not open microphone."); micTestStop = null; renderContent() }
                    return@thread
                }
                val play = if (micLoopback) VlkAudioEngine.createPlayer(48000, 1, 480, voiceComm = false) else null
                val shorts = ShortArray(480)
                try {
                    rec.startRecording(); play?.play()
                    while (!stopFlag.get()) {
                        val n = rec.read(shorts, 0, shorts.size)
                        if (n > 0) {
                            var sum = 0.0
                            for (i in 0 until n) { val f = shorts[i] / 32768.0; sum += f * f }
                            val rms = kotlin.math.sqrt(sum / n).toFloat()
                            val level = ((VlkDsp.linearToDb(rms) + 60f) / 60f).coerceIn(0f, 1f)
                            streamMeterBar?.level = level
                            if (micLoopback) play?.write(shorts, 0, n)
                        }
                    }
                } finally {
                    try { rec.stop() } catch (_: Exception) {}
                    try { rec.release() } catch (_: Exception) {}
                    try { play?.stop() } catch (_: Exception) {}
                    try { play?.release() } catch (_: Exception) {}
                }
            }
            micTestStop = { stopFlag.set(true); t.interrupt() }
            renderContent()
        }
    }

    private fun stopMicTest() {
        micTestStop?.invoke()
        micTestStop = null
        streamMeterBar?.level = 0f
    }

    private fun applySpeakerRouting(on: Boolean) {
        try {
            audioManager.mode = AudioManager.MODE_IN_COMMUNICATION
            @Suppress("DEPRECATION")
            audioManager.isSpeakerphoneOn = on
        } catch (_: Exception) {}
    }

    private fun generatePassphrase(): String {
        val alphabet = "23456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
        val rng = java.security.SecureRandom()
        return buildString {
            for (g in 0 until 4) {
                if (g > 0) append('-')
                for (i in 0 until 5) {
                    append(alphabet[rng.nextInt(alphabet.length)])
                }
            }
        }
    }

    private fun copyToClipboard(label: String, text: String) {
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        cm.setPrimaryClip(ClipData.newPlainText(label, text))
    }

    private fun readClipboard(): String {
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        return cm.primaryClip?.getItemAt(0)?.coerceToText(this)?.toString() ?: ""
    }

    private fun simpleWatcher(onText: (String) -> Unit): TextWatcher = object : TextWatcher {
        override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}
        override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {}
        override fun afterTextChanged(s: Editable?) { onText(s?.toString() ?: "") }
    }

    override fun onDestroy() {
        stopMicTest()
        closeFullscreen()
        screenShare.stopCapture(sendStop = true)
        camera.stopCamera(sendStop = true)
        p2pEngine.stop()
        streamEngine.stop()
        discovery.stop()
        VlkService.stop(this)
        super.onDestroy()
    }
}
