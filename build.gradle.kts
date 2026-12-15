// Top-level build file. Versions are pinned here; the app module
// applies them. Gradle itself cannot run in the Muse sandbox (JVM
// networking is reset there), so builds happen in GitHub Actions or
// Android Studio. See docs/kotlin-migration.md.
plugins {
    id("com.android.application") version "8.7.3" apply false
    id("org.jetbrains.kotlin.android") version "2.0.21" apply false
    id("org.jetbrains.kotlin.plugin.compose") version "2.0.21" apply false
}
