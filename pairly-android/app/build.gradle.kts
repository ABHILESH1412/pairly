import java.util.Properties

plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.compose)
}

android {
    namespace = "dev.pairly.android"
    compileSdk = 37
    ndkVersion = libs.versions.ndk.get()

    defaultConfig {
        applicationId = "io.github.abhilesh1412.pairly"
        minSdk = 26
        targetSdk = 37
        versionCode = 14
        versionName = "1.1.1"
    }

    // Release signing comes from keystore.properties next to this project (never committed):
    //   storeFile=/path/to/pairly-release.jks
    //   keyAlias=pairly
    // The passwords come from PAIRLY_STORE_PASSWORD / PAIRLY_KEY_PASSWORD, or storePassword= /
    // keyPassword= lines in the file if you prefer. Without it, release builds are signed with
    // the debug key: fine for testing on your own phone. Published ones are built and signed on
    // GitHub (.github/workflows/release.yml).
    val signing = rootProject.file("keystore.properties").takeIf { it.exists() }?.let { file ->
        Properties().apply { file.inputStream().use(::load) }
    }
    signingConfigs {
        if (signing != null) {
            create("release") {
                storeFile = file(signing.getProperty("storeFile"))
                storePassword = signing.getProperty("storePassword") ?: System.getenv("PAIRLY_STORE_PASSWORD")
                keyAlias = signing.getProperty("keyAlias")
                keyPassword = signing.getProperty("keyPassword")
                    ?: System.getenv("PAIRLY_KEY_PASSWORD")
                    ?: storePassword
            }
        }
    }

    buildTypes {
        // Development builds install next to the released app ("Pairly Dev"), since they can't
        // be signed with the release key; the release keeps the plain application id.
        debug {
            applicationIdSuffix = ".dev"
        }
        release {
            // -Ppairly.unsigned: left for .github/workflows/release.yml to sign.
            signingConfig = if (providers.gradleProperty("pairly.unsigned").isPresent) {
                null
            } else {
                signingConfigs.findByName("release") ?: signingConfigs.getByName("debug")
            }
            // Phones are arm64 (x86_64 is only for emulators, in debug builds). Without this,
            // libraries bring their code for every kind of processor.
            ndk {
                abiFilters += providers.gradleProperty("pairly.abis").getOrElse("arm64-v8a").split(",")
            }
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro",
            )
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildFeatures {
        compose = true
    }

    packaging {
        jniLibs {
            // JNA ships libjnidispatch.so already stripped; skip AGP's strip attempt.
            keepDebugSymbols += "**/libjnidispatch.so"
        }
    }
}

dependencies {
    implementation(project(":core-bindings"))

    implementation(libs.androidx.core.ktx)
    implementation(libs.androidx.lifecycle.runtime.ktx)
    implementation(libs.androidx.lifecycle.runtime.compose)
    implementation(libs.androidx.lifecycle.viewmodel.compose)
    implementation(libs.androidx.activity.compose)
    implementation(platform(libs.androidx.compose.bom))
    implementation(libs.androidx.compose.ui)
    implementation(libs.androidx.compose.ui.graphics)
    implementation(libs.androidx.compose.ui.tooling.preview)
    implementation(libs.androidx.compose.material3)
    implementation(libs.androidx.compose.material.icons)
    implementation(libs.androidx.camera.camera2)
    implementation(libs.androidx.camera.lifecycle)
    implementation(libs.androidx.camera.view)
    implementation(libs.androidx.exifinterface)
    implementation(libs.zxing.core)
    debugImplementation(libs.androidx.compose.ui.tooling)
}
