plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

// The embedded Tailscale node (android/tsnet-bridge) is built by CI into this
// .aar. Without it (local builds) the app compiles a stub of TailnetBridge.
val tailnetAar = file("libs/tailnet.aar")

android {
    namespace = "app.musiclib"
    compileSdk = 35
    // The Nix SDK is read-only and only has this version (flake.nix).
    buildToolsVersion = "35.0.0"
    defaultConfig {
        applicationId = "app.musiclib"
        minSdk = 26
        targetSdk = 35
        versionCode = 1
        versionName = "0.1"
        // The Go library is shipped for 64-bit ARM only (size).
        if (tailnetAar.exists()) ndk { abiFilters += "arm64-v8a" }
    }
    sourceSets["main"].java.srcDir(if (tailnetAar.exists()) "src/tailnet-real/kotlin" else "src/tailnet-stub/kotlin")
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions { jvmTarget = "17" }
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
    implementation("androidx.activity:activity-ktx:1.9.3")
    implementation("androidx.webkit:webkit:1.12.1")
    // Spotify App Remote: download spotify-app-remote-release-0.8.0.aar from
    // github.com/spotify/android-sdk/releases into app/libs/ (not committed).
    implementation(files("libs/spotify-app-remote-release-0.8.0.aar"))
    implementation("com.google.code.gson:gson:2.11.0")
    if (tailnetAar.exists()) implementation(files("libs/tailnet.aar"))
}
