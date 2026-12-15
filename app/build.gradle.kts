plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("org.jetbrains.kotlin.plugin.compose")
}

android {
    namespace = "id.efzyn.rustune"
    compileSdk = 35

    defaultConfig {
        applicationId = "id.efzyn.rustune"
        // Android 8.0: AAudio (exclusive mode) exists from API 26.
        // The maintainer's device runs Android 11.
        minSdk = 26
        targetSdk = 35
        versionCode = 400
        versionName = "0.4.0"

        // Rust core is built for arm64 only (see CI workflow); it is
        // copied into src/main/jniLibs/arm64-v8a/librustune.so there.
        ndk {
            abiFilters += "arm64-v8a"
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
            )
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions {
        jvmTarget = "17"
    }
    buildFeatures {
        compose = true
    }
    packaging {
        jniLibs {
            // The Rust cdylib must be extracted so cpal/AAudio can load
            // its dependencies the same way the Slint build did.
            useLegacyPackaging = true
        }
    }
}

dependencies {
    val composeBom = platform("androidx.compose:compose-bom:2024.12.01")
    implementation(composeBom)
    implementation("androidx.core:core-ktx:1.15.0")
    implementation("androidx.activity:activity-compose:1.9.3")
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.ui:ui-graphics")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.foundation:foundation")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.9.0")

    // MediaSession/notification/quick-toggle only. Decoding and output
    // stay in the Rust core; Media3 is never the player engine.
    implementation("androidx.media3:media3-session:1.5.1")
    implementation("androidx.media3:media3-common:1.5.1")
}
