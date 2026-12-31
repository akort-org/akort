import org.gradle.api.GradleException
import org.gradle.api.tasks.Exec

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("org.jetbrains.kotlin.plugin.compose")
}

val generatedJniLibsDir = layout.buildDirectory.dir("generated/jniLibs")
val workspaceRoot = rootProject.projectDir.resolve("../..").canonicalFile
val rustAbis = ((findProperty("akort.rustAbis") as? String) ?: "arm64-v8a,x86_64")
    .split(',')
    .map { it.trim() }
    .filter { it.isNotEmpty() }
require(rustAbis.isNotEmpty()) { "akort.rustAbis must declare at least one ABI" }

val rustProfile = ((findProperty("akort.rustProfile") as? String) ?: "release").trim()
val rustToolchain = ((findProperty("akort.rustToolchain") as? String)
    ?: System.getenv("RUSTUP_TOOLCHAIN")
    ?: "1.100.1").trim()

val resolvedVersionCode = (findProperty("akort.versionCode") as? String)?.trim()?.takeIf { it.isNotEmpty() }?.let { raw ->
    raw.toIntOrNull() ?: throw GradleException("akort.versionCode must be a positive integer, got '$raw'")
} ?: 10000
require(resolvedVersionCode > 0) { "akort.versionCode must be positive, got $resolvedVersionCode" }

val releaseStorePath = System.getenv("ANDROID_KEYSTORE_PATH")?.trim().orEmpty()
val releaseStorePassword = System.getenv("ANDROID_KEYSTORE_PASSWORD")?.trim().orEmpty()
val releaseKeyAlias = System.getenv("ANDROID_KEY_ALIAS")?.trim().orEmpty()
val releaseKeyPassword = System.getenv("ANDROID_KEY_PASSWORD")?.trim().orEmpty()

android {
    namespace = "dev.akort"
    compileSdk = 35

    defaultConfig {
        applicationId = "dev.akort.mobile"
        minSdk = 28
        targetSdk = 35
        versionCode = resolvedVersionCode
        versionName = "0.1.0"
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"

        ndk {
            abiFilters.addAll(rustAbis)
        }
    }

    signingConfigs {
        create("release") {
            if (releaseStorePath.isNotEmpty()) {
                storeFile = file(releaseStorePath)
            }
            if (releaseStorePassword.isNotEmpty()) {
                storePassword = releaseStorePassword
            }
            if (releaseKeyAlias.isNotEmpty()) {
                keyAlias = releaseKeyAlias
            }
            if (releaseKeyPassword.isNotEmpty()) {
                keyPassword = releaseKeyPassword
            }
        }
    }

    buildTypes {
        release {
            signingConfig = signingConfigs.getByName("release")
            isMinifyEnabled = false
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

    sourceSets {
        getByName("main") {
            jniLibs.srcDirs("src/main/jniLibs", generatedJniLibsDir)
            java.srcDirs(
                "../../../client/mobile-ffi/bindings/kotlin",
                "../../../client/mobile-ffi/android-adapter"
            )
        }
    }
}

val verifyReleaseSigningConfig by tasks.registering {
    group = "verification"
    description = "Fails release builds with a clear message if any signing environment variable is missing."
    doLast {
        val missing = listOf(
            "ANDROID_KEYSTORE_PATH" to releaseStorePath,
            "ANDROID_KEYSTORE_PASSWORD" to releaseStorePassword,
            "ANDROID_KEY_ALIAS" to releaseKeyAlias,
            "ANDROID_KEY_PASSWORD" to releaseKeyPassword,
        ).filter { (_, value) -> value.isEmpty() }.map { (name, _) -> name }
        if (missing.isNotEmpty()) {
            throw GradleException(
                "Release signing requires environment variable(s): ${missing.joinToString(", ")}"
            )
        }
        val keystoreFile = file(releaseStorePath)
        if (!keystoreFile.isFile) {
            throw GradleException(
                "ANDROID_KEYSTORE_PATH does not point to an existing file: $releaseStorePath"
            )
        }
    }
}

tasks.matching {
    it.name == "validateSigningRelease" ||
        it.name == "signReleaseBundle" ||
        it.name == "assembleRelease" ||
        it.name == "bundleRelease"
}.configureEach {
    dependsOn(verifyReleaseSigningConfig)
}

val buildAkortMobileFfiJniLibs by tasks.registering(Exec::class) {
    group = "build"
    description = "Cross-compiles libakort_mobile_ffi.so via cargo-ndk into generated jniLibs for Android ABIs."
    workingDir = workspaceRoot
    environment("RUSTUP_TOOLCHAIN", rustToolchain)
    // The library links most of the workspace, so only cargo knows whether it is current.
    outputs.upToDateWhen { false }
    outputs.dir(generatedJniLibsDir)
    doFirst {
        val outputDir = generatedJniLibsDir.get().asFile
        outputDir.deleteRecursively()
        outputDir.mkdirs()
        commandLine(
            buildList {
                add("cargo")
                add("ndk")
                rustAbis.forEach { abi ->
                    add("-t")
                    add(abi)
                }
                add("-o")
                add(outputDir.absolutePath)
                add("build")
                add("--locked")
                if (rustProfile.equals("release", ignoreCase = true)) {
                    add("--release")
                }
                add("-p")
                add("akort-mobile-ffi")
            }
        )
    }
}

tasks.matching { it.name == "mergeReleaseJniLibFolders" }
    .configureEach { dependsOn(buildAkortMobileFfiJniLibs) }

// Opt-in native build for debug so pure-JVM Gradle evaluation succeeds without NDK or cargo-ndk.
val autoBuildRustJniLibs = (findProperty("akort.buildRustJniLibs") as? String)?.toBoolean() == true ||
    System.getenv("AKORT_BUILD_RUST_JNILIBS") == "1"
if (autoBuildRustJniLibs) {
    tasks.matching {
        it.name.startsWith("merge") &&
            it.name.endsWith("JniLibFolders") &&
            it.name != "mergeReleaseJniLibFolders"
    }.configureEach { dependsOn(buildAkortMobileFfiJniLibs) }
}

dependencies {
    val composeBom = platform("androidx.compose:compose-bom:2025.02.00")
    implementation(composeBom)
    androidTestImplementation(composeBom)

    implementation("androidx.core:core-ktx:1.15.0")
    implementation("androidx.activity:activity-compose:1.10.0")
    implementation("androidx.lifecycle:lifecycle-runtime-ktx:2.8.7")
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.8.7")
    implementation("androidx.lifecycle:lifecycle-viewmodel-compose:2.8.7")
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.ui:ui-graphics")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.material:material-icons-extended")
    implementation("net.java.dev.jna:jna:5.16.0@aar")

    androidTestImplementation("androidx.compose.ui:ui-test-junit4")
    debugImplementation("androidx.compose.ui:ui-test-manifest")
}
