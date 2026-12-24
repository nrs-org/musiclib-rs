plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

// The embedded Tailscale node (android/tsnet-bridge) is built by CI into this
// .aar. Without it (local builds) the app compiles a stub of TailnetBridge.
val tailnetAar = file("libs/tailnet.aar")

// Version comes from the release tag: CI passes -PappVersion=0.2.0 or
// 0.2.0-beta.3 (tag v0.2.0 / v0.2.0-beta.3). versionCode orders them:
// major*1e6 + minor*1e4 + patch*100 + (stable 99, or the pre-release number 1..98),
// so 0.2.0-beta.3 < 0.2.0 < 0.2.1-beta.1 < 0.2.1.
val appVersion = (findProperty("appVersion") as String?) ?: "0.1.0"
val appVersionCode = Regex("""^(\d+)\.(\d+)\.(\d+)(?:-[A-Za-z]+\.(\d+))?$""").matchEntire(appVersion)
    ?.destructured?.let { (major, minor, patch, pre) ->
        require(major.toInt() < 2000 && minor.toInt() < 100 && patch.toInt() < 100 && (pre.isEmpty() || pre.toInt() in 1..98)) { "version out of range: $appVersion" }
        major.toInt() * 1_000_000 + minor.toInt() * 10_000 + patch.toInt() * 100 + (if (pre.isEmpty()) 99 else pre.toInt())
    } ?: error("appVersion must look like 1.2.3 or 1.2.3-beta.4, got: $appVersion")

android {
    namespace = "app.musiclib"
    compileSdk = 35
    // The Nix SDK is read-only and only has this version (flake.nix).
    buildToolsVersion = "35.0.0"
    defaultConfig {
        applicationId = "app.musiclib"
        minSdk = 26
        targetSdk = 35
        versionCode = appVersionCode
        versionName = appVersion
        // The Go library is shipped for 64-bit ARM only (size).
        if (tailnetAar.exists()) ndk { abiFilters += "arm64-v8a" }
    }
    sourceSets["main"].java.srcDir(if (tailnetAar.exists()) "src/tailnet-real/kotlin" else "src/tailnet-stub/kotlin")
    // Compress the Go library in the APK. The default stores it as is, which
    // adds its full size to every download; the installer unpacks it instead.
    packaging { jniLibs { useLegacyPackaging = true } }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions { jvmTarget = "17" }
    // Release = not debuggable (the debug build is much slower: no JIT-friendly
    // flags, debug checks). It is signed with the same key as debug, so a
    // release APK installs over a debug one and the fingerprint stays the same.
    buildTypes {
        release {
            isDebuggable = false
            isMinifyEnabled = false
            signingConfig = signingConfigs.getByName("debug")
        }
    }
    // CI signs with a fixed key (the one registered with Spotify): its
    // fingerprint must not change between builds. Locally the default debug
    // key is used.
    val ciKeystore = System.getenv("MUSICLIB_KEYSTORE")
    if (ciKeystore != null) {
        signingConfigs.getByName("debug") {
            storeFile = file(ciKeystore)
            storePassword = System.getenv("MUSICLIB_KEYSTORE_PASSWORD") ?: "android"
            keyAlias = System.getenv("MUSICLIB_KEY_ALIAS") ?: "androiddebugkey"
            keyPassword = System.getenv("MUSICLIB_KEY_PASSWORD") ?: "android"
        }
    }
}

dependencies {
    val media3 = "1.5.1"
    implementation("androidx.media3:media3-exoplayer:$media3")
    implementation("androidx.media3:media3-exoplayer-hls:$media3")
    implementation("androidx.media3:media3-session:$media3")
    // HTTP/2 for the live edge stream (EdgeHttp).
    implementation("androidx.media3:media3-datasource-okhttp:$media3")
    implementation("androidx.activity:activity-ktx:1.9.3")
    implementation("androidx.webkit:webkit:1.12.1")
    // Spotify App Remote: download spotify-app-remote-release-0.8.0.aar from
    // github.com/spotify/android-sdk/releases into app/libs/ (not committed).
    implementation(files("libs/spotify-app-remote-release-0.8.0.aar"))
    implementation("com.google.code.gson:gson:2.11.0")
    if (tailnetAar.exists()) implementation(files("libs/tailnet.aar"))
}
