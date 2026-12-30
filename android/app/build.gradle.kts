plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.plugin.compose")
}

import java.util.Properties
import javax.inject.Inject

// Release signing: android/keystore.properties (never committed) with storeFile, storePassword,
// keyAlias and keyPassword. Without it, release builds are signed with the local debug key.
val signingProps = rootProject.file("keystore.properties").takeIf { it.isFile }?.let { f ->
    Properties().apply { f.inputStream().use { load(it) } }
}

/** Cross-compiles anybridge-ffi with cargo-ndk and generates the UniFFI Kotlin bindings. */
abstract class BuildRustTask : DefaultTask() {
    @get:OutputDirectory abstract val jniOut: DirectoryProperty
    @get:OutputDirectory abstract val kotlinOut: DirectoryProperty
    @get:InputFiles @get:PathSensitive(PathSensitivity.RELATIVE) abstract val rustSources: ConfigurableFileCollection
    @get:Input abstract val profile: Property<String>
    @get:Internal abstract val script: RegularFileProperty
    @get:Inject abstract val execOps: ExecOperations

    @TaskAction
    fun run() {
        execOps.exec {
            commandLine(
                script.get().asFile.absolutePath,
                jniOut.get().asFile.absolutePath,
                kotlinOut.get().asFile.absolutePath,
                profile.get(),
            )
        }
    }
}

android {
    namespace = "dev.anybridge.app"
    compileSdk = 37

    defaultConfig {
        applicationId = "dev.anybridge.app"
        minSdk = 29
        targetSdk = 37
        // Keep in step with Cargo.toml (scripts/set-version.sh). The code is derived from the name
        // so it always increases: 1.2.3 -> 1_002_003. Obtainium and Android need that.
        versionName = "0.1.1"
        versionCode = versionName!!.split(".").map { it.toInt() }.let { (a, b, c) -> a * 1_000_000 + b * 1_000 + c }
        ndk { abiFilters += listOf("arm64-v8a") }
    }

    signingConfigs {
        if (signingProps != null) {
            create("release") {
                storeFile = file(signingProps.getProperty("storeFile"))
                storePassword = signingProps.getProperty("storePassword")
                keyAlias = signingProps.getProperty("keyAlias")
                keyPassword = signingProps.getProperty("keyPassword")
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            signingConfig = if (signingProps != null) {
                signingConfigs.getByName("release")
            } else {
                logger.warn("anybridge: no android/keystore.properties; signing the release APK with the debug key")
                signingConfigs.getByName("debug")
            }
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildFeatures { compose = true }

    packaging {
        jniLibs.useLegacyPackaging = false
    }
}

androidComponents {
    onVariants { variant ->
        val cap = variant.name.replaceFirstChar { it.uppercase() }
        val task = tasks.register<BuildRustTask>("buildRust$cap") {
            val repo = rootProject.file("..")
            script.set(File(repo, "scripts/build-android-rust.sh"))
            rustSources.from(
                fileTree(File(repo, "crates")) { include("**/*.rs", "**/Cargo.toml") },
                File(repo, "Cargo.toml"),
                File(repo, "Cargo.lock"),
                File(repo, "scripts/build-android-rust.sh"),
            )
            // Always ship an optimized core; debug Rust is very slow at Noise crypto.
            profile.set("release")
        }
        variant.sources.jniLibs?.addGeneratedSourceDirectory(task, BuildRustTask::jniOut)
        variant.sources.java?.addGeneratedSourceDirectory(task, BuildRustTask::kotlinOut)
    }
}

dependencies {
    val composeBom = platform("androidx.compose:compose-bom:2026.09.00")
    implementation(composeBom)
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.material:material-icons-core")
    implementation("androidx.activity:activity-compose:1.12.4")
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.11.0")
    implementation("androidx.core:core-ktx:1.19.0")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.11.0")
    implementation("net.java.dev.jna:jna:5.18.1@aar")
    implementation("com.journeyapps:zxing-android-embedded:4.3.0")
}
