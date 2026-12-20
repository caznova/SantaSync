plugins {
    id("com.android.application") version "9.5.2"
    id("org.jetbrains.kotlin.plugin.compose") version "2.4.21"
}

android {
    namespace = "io.acaz.ssync"
    compileSdk = 36
    defaultConfig {
        applicationId = "io.acaz.ssync"
        minSdk = 29
        targetSdk = 36
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
        ndk { abiFilters += listOf("arm64-v8a", "x86_64") }
        versionCode = 1
        versionName = "0.1.0"
        resValue("string", "private_default_server_url", System.getenv("SSYNC_PRIVATE_DEFAULT_URL") ?: "")
    }
    buildTypes {
        create("demo") {
            initWith(getByName("debug"))
            applicationIdSuffix = ".demo"
            matchingFallbacks += "debug"
        }
    }
    sourceSets {
        for (type in listOf("debug", "release")) {
            getByName(type).kotlin.directories.add("src/real/java")
        }
        // A demo unit test already has FakeVault on its app classpath.
        for (set in listOf("demo", "testDebug", "testRelease", "androidTestDebug")) {
            getByName(set).kotlin.directories.add("src/fake/java")
            getByName(set).resources.directories.add("src/fake/resources")
        }
    }
    buildFeatures { compose = true; resValues = true }
    testOptions { unitTests.isReturnDefaultValues = true }
    lint { warningsAsErrors = false; abortOnError = true }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

dependencies {
    implementation("net.java.dev.jna:jna:5.19.1@aar")
    // Newer Compose BOMs and Navigation 2.10 require compileSdk 37.
    implementation(platform("androidx.compose:compose-bom:2026.06.01"))
    implementation("androidx.compose.material3:material3")
    implementation("androidx.activity:activity-compose:1.13.0")
    implementation("androidx.lifecycle:lifecycle-viewmodel-compose:2.10.0")
    implementation("androidx.navigation:navigation-compose:2.9.8")
    implementation("androidx.media3:media3-exoplayer:1.11.1")
    implementation("androidx.media3:media3-ui:1.11.1")
    implementation("androidx.work:work-runtime:2.12.0")
    implementation("io.coil-kt.coil3:coil-compose:3.5.0")
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.10.0")
    implementation("androidx.biometric:biometric:1.1.0")
    implementation("androidx.fragment:fragment:1.5.4")
    implementation("androidx.documentfile:documentfile:1.0.0")
    implementation("androidx.compose.material:material-icons-extended")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.2")
    androidTestImplementation(platform("androidx.compose:compose-bom:2026.06.01"))
    androidTestImplementation("androidx.compose.ui:ui-test-junit4")
    androidTestImplementation("androidx.test:runner:1.7.0")
    testImplementation("junit:junit:4.13.2")
    testImplementation("org.jetbrains.kotlinx:kotlinx-coroutines-test:1.10.2")
}

// The AAR supplies Android's libjnidispatch; only this JVM process needs the desktop JNA jar.
val desktopJna = configurations.create("desktopJna") { isCanBeConsumed = false }
dependencies.add(desktopJna.name, "net.java.dev.jna:jna:5.19.1@jar")
val repo = rootProject.projectDir.parentFile
val hostOutput = repo.resolve("target/release")
val androidTarget = repo.resolve("target/android-binding")
// Rust 1.94 can produce a misaligned Mach-O string table rejected by newer dyld.
// Use the same pinned rustup toolchain for both host fixtures, regardless of PATH.
val bindingRust = "1.99.0"
val hostAndroid = tasks.register<Exec>("buildHostAndroidBinding") {
    workingDir(repo)
    commandLine("rustup", "run", bindingRust, "cargo", "build", "--locked", "--release", "--manifest-path", "android/native/Cargo.toml",
        "--target-dir", androidTarget.absolutePath)
    if (System.getProperty("os.name").lowercase().contains("mac")) {
        doLast {
            val dylib = androidTarget.resolve("release/libssync_android.dylib").absolutePath
            ProcessBuilder("codesign", "--remove-signature", dylib)
                .directory(repo).inheritIO().start().waitFor()
            val alignRc = ProcessBuilder("python3", "scripts/fix-dylib-stroff.py", dylib)
                .directory(repo).inheritIO().start().waitFor()
            check(alignRc == 0) { "fix-dylib-stroff.py failed with exit $alignRc" }
            val signRc = ProcessBuilder("codesign", "-f", "-s", "-", dylib)
                .directory(repo).inheritIO().start().waitFor()
            check(signRc == 0) { "codesign failed with exit $signRc" }
        }
    }
}
val hostCore = tasks.register<Exec>("buildHostBindingFixture") {
    workingDir(repo)
    commandLine("rustup", "run", bindingRust, "cargo", "build", "--locked", "--release", "-p", "ssync-ffi", "--lib", "--example", "binding_fixture",
        "--target-dir", repo.resolve("target").absolutePath)
}

// Different Cargo workspaces must neither overwrite each other's primary artifacts
// nor spend two build-job budgets in parallel.
hostAndroid.configure { mustRunAfter(hostCore) }

tasks.withType<Test>().matching { it.name == "testDebugUnitTest" }.configureEach {
    exclude("**/BindingIntegrationTest*")
}

tasks.register<Test>("bindingIntegrationTest") {
    group = "verification"
    description = "Drive the generated Kotlin API against a native host core and loopback vault."
    dependsOn(hostCore, hostAndroid)
    val debug = tasks.named<Test>("testDebugUnitTest").get()
    testClassesDirs = debug.testClassesDirs
    classpath = desktopJna + debug.classpath
    include("**/BindingIntegrationTest.class")
    systemProperty("jna.library.path", androidTarget.resolve("release").absolutePath)
    systemProperty("ssync.fixture", hostOutput.resolve("examples/binding_fixture").absolutePath)
    // Each invocation tests a newly started peer; do not reuse a previous green result.
    outputs.upToDateWhen { false }
}
