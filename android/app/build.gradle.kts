import java.util.Properties

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

val keystoreProps = Properties()
val keystorePropsFile = rootProject.file("keystore.properties")
if (keystorePropsFile.exists()) {
    keystorePropsFile.inputStream().use { keystoreProps.load(it) }
}
val releaseStoreFile = System.getenv("VLK_KEYSTORE_PATH") ?: keystoreProps.getProperty("storeFile")
val releaseStorePassword = System.getenv("VLK_KEYSTORE_PASSWORD") ?: keystoreProps.getProperty("storePassword")
val releaseKeyAlias = System.getenv("VLK_KEY_ALIAS") ?: keystoreProps.getProperty("keyAlias")
val releaseKeyPassword = System.getenv("VLK_KEY_PASSWORD") ?: keystoreProps.getProperty("keyPassword")
val hasReleaseKeystore = !releaseStoreFile.isNullOrBlank() &&
    !releaseStorePassword.isNullOrBlank() &&
    !releaseKeyAlias.isNullOrBlank() &&
    !releaseKeyPassword.isNullOrBlank()
val allowDebugSigning = (findProperty("allowDebugSigning") as? String)?.toBoolean() ?: false

android {
    namespace = "com.cryptypus.voicelink"
    compileSdk = 35

    defaultConfig {
        applicationId = "com.cryptypus.voicelink"
        minSdk = 24
        targetSdk = 34
        versionCode = 11
        versionName = "2.1.0-kotlin"
    }

    signingConfigs {
        if (hasReleaseKeystore) {
            create("release") {
                storeFile = file(releaseStoreFile!!)
                storePassword = releaseStorePassword
                keyAlias = releaseKeyAlias
                keyPassword = releaseKeyPassword
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            isShrinkResources = false
            signingConfig = when {
                hasReleaseKeystore -> signingConfigs.getByName("release")
                allowDebugSigning -> {
                    logger.warn("WARNING: Release APK signed with debug keystore via -PallowDebugSigning=true. Do NOT distribute.")
                    signingConfigs.getByName("debug")
                }
                else -> throw GradleException(
                    "Release signing credentials missing. Provide keystore.properties or VLK_KEYSTORE_* env vars, " +
                        "or pass -PallowDebugSigning=true for local test builds."
                )
            }
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
            )
        }
        debug {
            isDebuggable = true
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions {
        jvmTarget = "17"
    }
    packaging {
        resources {
            excludes += setOf(
                "META-INF/BCKEY.*",
                "META-INF/DEPENDENCIES",
                "META-INF/LICENSE*",
                "META-INF/NOTICE*",
                "META-INF/versions/9/OSGI-INF/MANIFEST.MF"
            )
        }
    }
}

dependencies {
    implementation("androidx.core:core-ktx:1.13.1")
    implementation("androidx.appcompat:appcompat:1.6.1")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.7.3")
    implementation("org.bouncycastle:bcprov-jdk18on:1.79")
}
