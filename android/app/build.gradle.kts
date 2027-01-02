plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "com.arlink2"
    compileSdk = 34

    defaultConfig {
        applicationId = "com.arlink2"
        minSdk = 24
        targetSdk = 34
        // v2.3.2：新增「分组(换组码)」与「设备拉黑」
        versionCode = 20
        versionName = "2.5.11"

        // 锁 NDK r28：保证 16KB 页对齐，Android 15 新机（三星 S24 等）不闪退
        ndkVersion = "28.2.13676358"

        ndk {
            abiFilters += "arm64-v8a"
        }
    }

    // AGP 8.x 默认关闭 BuildConfig 生成；MainActivity 用它打印真实版本号。
    buildFeatures {
        buildConfig = true
    }

    // ── 发布签名（分发必需）────────────────────────────────
    // 密钥文件位于仓库外 /Users/xtap/.android/arlink-release.keystore，绝不进 git。
    // 环境变量由 build_release_apk.sh 提供；缺环境变量则报错，避免误打未签名包。
    signingConfigs {
        create("release") {
            val ks = System.getenv("ARLINK_KEYSTORE_FILE")
                ?: "/Users/xtap/.android/arlink-release.keystore"
            storeFile = file(ks)
            storePassword = System.getenv("ARLINK_KEYSTORE_PASSWORD")
                ?: error("缺少 ARLINK_KEYSTORE_PASSWORD 环境变量（见 build_release_apk.sh）")
            keyAlias = System.getenv("ARLINK_KEY_ALIAS") ?: "arlink"
            keyPassword = System.getenv("ARLINK_KEY_PASSWORD")
                ?: error("缺少 ARLINK_KEY_PASSWORD 环境变量（见 build_release_apk.sh）")
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
            )
            // release 必须用自有稳定签名，朋友才能覆盖安装升级
            signingConfig = signingConfigs.getByName("release")
        }
        debug {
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

    sourceSets {
        getByName("main") {
            jniLibs.srcDirs("src/main/jniLibs")
        }
    }

    packaging {
        resources {
            excludes += "/META-INF/{AL2.0,LGPL2.1}"
        }
    }
}

dependencies {
    implementation("androidx.core:core-ktx:1.12.0")
    implementation("androidx.appcompat:appcompat:1.6.1")
    implementation("com.google.android.material:material:1.11.0")
    implementation("androidx.webkit:webkit:1.10.0")
}
