import org.gradle.api.tasks.Exec

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("org.jetbrains.kotlin.plugin.compose")
}

val generatedJniLibsDir = layout.buildDirectory.dir("generated/jniLibs")

android {
    namespace = "dev.akort"
    compileSdk = 35

    defaultConfig {
        applicationId = "dev.akort.mobile"
        minSdk = 28
        targetSdk = 35
        versionCode = 10000
        versionName = "1.0.0"
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
    }

    buildTypes {
        release {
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
                "../../../crates/akort-mobile-ffi/bindings/kotlin",
                "../../../crates/akort-mobile-ffi/android-adapter"
            )
        }
    }
}

val workspaceRoot = rootProject.projectDir.resolve("../..").canonicalFile
val ffiCrateDir = workspaceRoot.resolve("crates/akort-mobile-ffi")
val rustAbis = ((findProperty("akort.rustAbis") as? String) ?: "arm64-v8a,x86_64")
    .split(',')
    .map { it.trim() }
    .filter { it.isNotEmpty() }
val rustProfile = ((findProperty("akort.rustProfile") as? String) ?: "release").trim()
val rustToolchain = ((findProperty("akort.rustToolchain") as? String)
    ?: System.getenv("RUSTUP_TOOLCHAIN")
    ?: "1.100.1").trim()

val buildAkortMobileFfiJniLibs by tasks.registering(Exec::class) {
    group = "build"
    description = "Cross-compiles libakort_mobile_ffi.so via cargo-ndk into generated jniLibs for Android ABIs."
    workingDir = workspaceRoot
    environment("RUSTUP_TOOLCHAIN", rustToolchain)
    if (ffiCrateDir.exists()) {
        inputs.dir(ffiCrateDir.resolve("src"))
        inputs.file(ffiCrateDir.resolve("Cargo.toml"))
    }
    outputs.dir(generatedJniLibsDir)
    doFirst {
        val outputDir = generatedJniLibsDir.get().asFile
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
                if (rustProfile.equals("release", ignoreCase = true)) {
                    add("--release")
                }
                add("-p")
                add("akort-mobile-ffi")
            }
        )
    }
}

// Opt-in native build so pure-JVM/CI Gradle evaluation succeeds without NDK or cargo-ndk
val autoBuildRustJniLibs = (findProperty("akort.buildRustJniLibs") as? String)?.toBoolean() == true ||
    System.getenv("AKORT_BUILD_RUST_JNILIBS") == "1"
if (autoBuildRustJniLibs) {
    tasks.matching { it.name.startsWith("merge") && it.name.endsWith("JniLibFolders") }
        .configureEach { dependsOn(buildAkortMobileFfiJniLibs) }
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
