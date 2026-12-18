#!/usr/bin/env python3
"""Generate ios/SsyncIOSApp/SsyncIOS.xcodeproj for the SsyncIOS iOS app.

Creates a deterministic project with three targets:
  - SsyncIOS                    (iOS app, SwiftUI, links SsyncIOSCore from ../SsyncIOSKit)
  - SsyncIOSIntegrationTests    (XCTest bundle hosted by SsyncIOS)
  - SsyncIOSUITests             (XCUITest bundle targeting SsyncIOS)

Run from anywhere: python3 ios/scripts/generate-xcodeproj.py
"""

import hashlib
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)                       # ios/
APP_DIR = os.path.join(ROOT, "SsyncIOSApp")
PROJ_DIR = os.path.join(APP_DIR, "SsyncIOS.xcodeproj")

APP_SOURCES = [
    "SsyncIOSApp.swift",
    "AppContainer.swift",
    "FakeVaultClient.swift",
    "ImportSession.swift",
    "PhotoDayPickerSheet.swift",
    "SetupLockedViews.swift",
    "MainTabAndFilesViews.swift",
    "MediaAndListsViews.swift",
    "SettingsViews.swift",
]
APP_RESOURCES = ["Resources"]  # en.lproj/Localizable.strings, th.lproj/Localizable.strings, Assets.xcassets
ITEST_SOURCES = [
    "SsyncIntegrationSupport.swift",
    "RealVaultIntegrationTests.swift",
    "UploadBusyRealServerTests.swift",
    "RateLimitRealServerTests.swift",
    "ZeroPlaintextContainerAuditTests.swift",
]
UITEST_SOURCES = ["SsyncIOSUITests.swift"]


def oid(*parts: str) -> str:
    """Deterministic 24-hex object id."""
    return hashlib.md5("|".join(parts).encode()).hexdigest()[:24].upper()


def q(x: str) -> str:
    if all(c.isalnum() or c in "._/" for c in x) and x:
        return x
    return '"%s"' % x


def build() -> str:
    ids = {}
    lines = []
    o = lines.append

    def add(*parts):
        key = parts[0]
        val = oid(*parts)
        ids[key] = val
        return val

    # ---- file refs / build files -------------------------------------------
    app_src_refs = [(s, add("appsrc", s)) for s in APP_SOURCES]
    assets_ref = add("appres", "Assets.xcassets")
    languages = ("en", "th")
    localized = ("Localizable.strings", "Export.strings", "InfoPlist.strings")
    app_res_bf = [
        ("Assets.xcassets", add("appresbf", "Assets.xcassets"), assets_ref),
        *((name, add("appresbf", name), oid("vgroup", name)) for name in localized),
    ]
    itest_src_refs = [(s, add("itsrc", s)) for s in ITEST_SOURCES]
    uitest_src_refs = [(s, add("uisrc", s)) for s in UITEST_SOURCES]
    app_src_bf = [(s, add("appsrcbf", s)) for s in APP_SOURCES]
    itest_src_bf = [(s, add("itsrcbf", s)) for s in ITEST_SOURCES]
    uitest_src_bf = [(s, add("uisrcbf", s)) for s in UITEST_SOURCES]

    product_app = add("prod", "SsyncIOS.app")
    product_itest = add("prod", "SsyncIOSIntegrationTests.xctest")
    product_uitest = add("prod", "SsyncIOSUITests.xctest")

    pkg_ref = add("pkgref", "SsyncIOSKit")
    pkg_prod_core_app = add("pkgprod", "core-app")
    pkg_prod_core_itest = add("pkgprod", "core-itest")

    target_app = add("target", "app")
    target_itest = add("target", "itest")
    target_uitest = add("target", "uitest")

    phases = {
        "app_sources": add("phase", "app_sources"),
        "app_frameworks": add("phase", "app_frameworks"),
        "app_resources": add("phase", "app_resources"),
        "itest_sources": add("phase", "itest_sources"),
        "itest_frameworks": add("phase", "itest_frameworks"),
        "uitest_sources": add("phase", "uitest_sources"),
        "uitest_frameworks": add("phase", "uitest_frameworks"),
    }

    cfg_proj_debug = add("cfg", "proj", "debug")
    cfg_proj_release = add("cfg", "proj", "release")
    cfg_app_debug = add("cfg", "app", "debug")
    cfg_app_release = add("cfg", "app", "release")
    cfg_itest_debug = add("cfg", "itest", "debug")
    cfg_itest_release = add("cfg", "itest", "release")
    cfg_uitest_debug = add("cfg", "uitest", "debug")
    cfg_uitest_release = add("cfg", "uitest", "release")
    cfgl_proj = add("cfgl", "proj")
    cfgl_app = add("cfgl", "app")
    cfgl_itest = add("cfgl", "itest")
    cfgl_uitest = add("cfgl", "uitest")

    main_group = add("group", "main")
    products_group = add("group", "products")
    app_group = add("group", "SsyncIOS")
    res_group = add("group", "Resources")
    itest_group = add("group", "SsyncIOSIntegrationTests")
    uitest_group = add("group", "SsyncIOSUITests")

    project_id = add("project", "root")

    # ---- header -------------------------------------------------------------
    o("// !$*UTF8*$!")
    o("{")
    o("\tarchiveVersion = 1;")
    o("\tclasses = {")
    o("\t};")
    o("\tobjectVersion = 56;")
    o("\tobjects = {")
    o("")

    # ---- PBXBuildFile -------------------------------------------------------
    o("/* Begin PBXBuildFile section */")
    for (s, bf), (_, ref) in zip(app_src_bf, app_src_refs):
        o(f"\t\t{bf} /* {s} in Sources */ = {{isa = PBXBuildFile; fileRef = {ref} /* {s} */; }};")
    for (r, bf, ref) in app_res_bf:
        o(f"\t\t{bf} /* {r} in Resources */ = {{isa = PBXBuildFile; fileRef = {ref} /* {r} */; }};")
    for (s, bf), (_, ref) in zip(itest_src_bf, itest_src_refs):
        o(f"\t\t{bf} /* {s} in Sources */ = {{isa = PBXBuildFile; fileRef = {ref} /* {s} */; }};")
    for (s, bf), (_, ref) in zip(uitest_src_bf, uitest_src_refs):
        o(f"\t\t{bf} /* {s} in Sources */ = {{isa = PBXBuildFile; fileRef = {ref} /* {s} */; }};")
    o(f"\t\t{add('bf','core-app')} /* SsyncIOSCore in Frameworks */ = {{isa = PBXBuildFile; productRef = {pkg_prod_core_app} /* SsyncIOSCore */; }};")
    o(f"\t\t{add('bf','core-itest')} /* SsyncIOSCore in Frameworks */ = {{isa = PBXBuildFile; productRef = {pkg_prod_core_itest} /* SsyncIOSCore */; }};")
    o("/* End PBXBuildFile section */")
    o("")

    # ---- PBXFileReference ---------------------------------------------------
    o("/* Begin PBXFileReference section */")
    o(f"\t\t{product_app} /* SsyncIOS.app */ = {{isa = PBXFileReference; explicitFileType = wrapper.application; includeInIndex = 0; path = SsyncIOS.app; sourceTree = BUILT_PRODUCTS_DIR; }};")
    o(f"\t\t{product_itest} /* SsyncIOSIntegrationTests.xctest */ = {{isa = PBXFileReference; explicitFileType = wrapper.cfbundle; includeInIndex = 0; path = SsyncIOSIntegrationTests.xctest; sourceTree = BUILT_PRODUCTS_DIR; }};")
    o(f"\t\t{product_uitest} /* SsyncIOSUITests.xctest */ = {{isa = PBXFileReference; explicitFileType = wrapper.cfbundle; includeInIndex = 0; path = SsyncIOSUITests.xctest; sourceTree = BUILT_PRODUCTS_DIR; }};")
    for (s, ref) in app_src_refs:
        if s == "FakeVaultClient.swift":
            path = f"../SsyncIOSKit/Sources/SsyncIOSFake/{s}"
            o(f"\t\t{ref} /* {s} */ = {{isa = PBXFileReference; lastKnownFileType = sourcecode.swift; name = {s}; path = {path}; sourceTree = SOURCE_ROOT; }};")
            continue
        o(f"\t\t{ref} /* {s} */ = {{isa = PBXFileReference; lastKnownFileType = sourcecode.swift; path = {q(s)}; sourceTree = \"<group>\"; }};")
    o(f"\t\t{assets_ref} /* Assets.xcassets */ = {{isa = PBXFileReference; lastKnownFileType = folder.assetcatalog; path = Resources/Assets.xcassets; sourceTree = \"<group>\"; }};")
    for name in localized:
        for lang in languages:
            path = f"{lang}.lproj/{name}"
            ref = oid("appres", path)
            o(f'\t\t{ref} /* {lang} */ = {{isa = PBXFileReference; lastKnownFileType = text.plist.strings; name = {lang}; path = Resources/{path}; sourceTree = "<group>"; }};')
    for (s, ref) in itest_src_refs:
        o(f"\t\t{ref} /* {s} */ = {{isa = PBXFileReference; lastKnownFileType = sourcecode.swift; path = {q(s)}; sourceTree = \"<group>\"; }};")
    for (s, ref) in uitest_src_refs:
        o(f"\t\t{ref} /* {s} */ = {{isa = PBXFileReference; lastKnownFileType = sourcecode.swift; path = {q(s)}; sourceTree = \"<group>\"; }};")
    o("/* End PBXFileReference section */")
    o("")

    # ---- variant groups -----------------------------------------------------
    o("/* Begin PBXVariantGroup section */")
    for name in localized:
        group = oid("vgroup", name)
        o(f"\t\t{group} /* {name} */ = {{")
        o("\t\t\tisa = PBXVariantGroup;")
        o("\t\t\tchildren = (")
        for lang in languages:
            ref = oid("appres", f"{lang}.lproj/{name}")
            o(f"\t\t\t\t{ref} /* {lang} */,")
        o("\t\t\t);")
        o(f"\t\t\tname = {name};")
        o('\t\t\tsourceTree = "<group>";')
        o("\t\t};")
    o("/* End PBXVariantGroup section */")
    o("")

    # ---- groups -------------------------------------------------------------
    o("/* Begin PBXGroup section */")
    o(f"\t\t{main_group} = {{")
    o("\t\t\tisa = PBXGroup;")
    o("\t\t\tchildren = (")
    o(f"\t\t\t\t{app_group} /* SsyncIOS */,")
    o(f"\t\t\t\t{itest_group} /* SsyncIOSIntegrationTests */,")
    o(f"\t\t\t\t{uitest_group} /* SsyncIOSUITests */,")
    o(f"\t\t\t\t{products_group} /* Products */,")
    o("\t\t\t);")
    o("\t\t\tsourceTree = \"<group>\";")
    o("\t\t};")
    o(f"\t\t{products_group} /* Products */ = {{")
    o("\t\t\tisa = PBXGroup;")
    o("\t\t\tchildren = (")
    o(f"\t\t\t\t{product_app} /* SsyncIOS.app */,")
    o(f"\t\t\t\t{product_itest} /* SsyncIOSIntegrationTests.xctest */,")
    o(f"\t\t\t\t{product_uitest} /* SsyncIOSUITests.xctest */,")
    o("\t\t\t);")
    o("\t\t\tname = Products;")
    o("\t\t\tsourceTree = \"<group>\";")
    o("\t\t};")
    o(f"\t\t{app_group} /* SsyncIOS */ = {{")
    o("\t\t\tisa = PBXGroup;")
    o("\t\t\tchildren = (")
    for (s, ref) in app_src_refs:
        o(f"\t\t\t\t{ref} /* {s} */,")
    o(f"\t\t\t\t{assets_ref} /* Assets.xcassets */,")
    for name in localized:
        o(f"\t\t\t\t{oid('vgroup', name)} /* {name} */,")
    o("\t\t\t);")
    o("\t\t\tpath = SsyncIOS;")
    o("\t\t\tsourceTree = \"<group>\";")
    o("\t\t};")
    o(f"\t\t{itest_group} /* SsyncIOSIntegrationTests */ = {{")
    o("\t\t\tisa = PBXGroup;")
    o("\t\t\tchildren = (")
    for (s, ref) in itest_src_refs:
        o(f"\t\t\t\t{ref} /* {s} */,")
    o("\t\t\t);")
    o("\t\t\tpath = SsyncIOSIntegrationTests;")
    o("\t\t\tsourceTree = \"<group>\";")
    o("\t\t};")
    o(f"\t\t{uitest_group} /* SsyncIOSUITests */ = {{")
    o("\t\t\tisa = PBXGroup;")
    o("\t\t\tchildren = (")
    for (s, ref) in uitest_src_refs:
        o(f"\t\t\t\t{ref} /* {s} */,")
    o("\t\t\t);")
    o("\t\t\tpath = SsyncIOSUITests;")
    o("\t\t\tsourceTree = \"<group>\";")
    o("\t\t};")
    o("/* End PBXGroup section */")
    o("")

    # Hosted bundles must link after the app executable exists (including clean builds).
    for label in ("itest", "uitest"):
        proxy = oid("app-proxy", label)
        dep = oid("app-dependency", label)
        o(f"\t\t{proxy} = {{isa = PBXContainerItemProxy; containerPortal = {project_id}; proxyType = 1; remoteGlobalIDString = {target_app}; remoteInfo = SsyncIOS; }};")
        o(f"\t\t{dep} = {{isa = PBXTargetDependency; target = {target_app}; targetProxy = {proxy}; }};")

    # ---- native targets -----------------------------------------------------
    o("/* Begin PBXNativeTarget section */")
    o(f"\t\t{target_app} /* SsyncIOS */ = {{")
    o("\t\t\tisa = PBXNativeTarget;")
    o(f"\t\t\tbuildConfigurationList = {cfgl_app} /* Build configuration list for PBXNativeTarget \"SsyncIOS\" */;")
    o("\t\t\tbuildPhases = (")
    o(f"\t\t\t\t{phases['app_sources']} /* Sources */,")
    o(f"\t\t\t\t{phases['app_frameworks']} /* Frameworks */,")
    o(f"\t\t\t\t{phases['app_resources']} /* Resources */,")
    o("\t\t\t);")
    o("\t\t\tbuildRules = (")
    o("\t\t\t);")
    o("\t\t\tdependencies = (")
    o("\t\t\t);")
    o("\t\t\tname = SsyncIOS;")
    o("\t\t\tpackageProductDependencies = (")
    o(f"\t\t\t\t{pkg_prod_core_app} /* SsyncIOSCore */,")
    o("\t\t\t);")
    o("\t\t\tproductName = SsyncIOS;")
    o(f"\t\t\tproductReference = {product_app} /* SsyncIOS.app */;")
    o("\t\t\tproductType = \"com.apple.product-type.application\";")
    o("\t\t};")
    o(f"\t\t{target_itest} /* SsyncIOSIntegrationTests */ = {{")
    o("\t\t\tisa = PBXNativeTarget;")
    o(f"\t\t\tbuildConfigurationList = {cfgl_itest} /* Build configuration list for PBXNativeTarget \"SsyncIOSIntegrationTests\" */;")
    o("\t\t\tbuildPhases = (")
    o(f"\t\t\t\t{phases['itest_sources']} /* Sources */,")
    o(f"\t\t\t\t{phases['itest_frameworks']} /* Frameworks */,")
    o("\t\t\t);")
    o("\t\t\tbuildRules = (")
    o("\t\t\t);")
    o("\t\t\tdependencies = (")
    o(f"\t\t\t\t{oid('app-dependency', 'itest')},")
    o("\t\t\t);")
    o("\t\t\tname = SsyncIOSIntegrationTests;")
    o("\t\t\tpackageProductDependencies = (")
    o(f"\t\t\t\t{pkg_prod_core_itest} /* SsyncIOSCore */,")
    o("\t\t\t);")
    o("\t\t\tproductName = SsyncIOSIntegrationTests;")
    o(f"\t\t\tproductReference = {product_itest} /* SsyncIOSIntegrationTests.xctest */;")
    o("\t\t\tproductType = \"com.apple.product-type.bundle.unit-test\";")
    o("\t\t};")
    o(f"\t\t{target_uitest} /* SsyncIOSUITests */ = {{")
    o("\t\t\tisa = PBXNativeTarget;")
    o(f"\t\t\tbuildConfigurationList = {cfgl_uitest} /* Build configuration list for PBXNativeTarget \"SsyncIOSUITests\" */;")
    o("\t\t\tbuildPhases = (")
    o(f"\t\t\t\t{phases['uitest_sources']} /* Sources */,")
    o(f"\t\t\t\t{phases['uitest_frameworks']} /* Frameworks */,")
    o("\t\t\t);")
    o("\t\t\tbuildRules = (")
    o("\t\t\t);")
    o("\t\t\tdependencies = (")
    o(f"\t\t\t\t{oid('app-dependency', 'uitest')},")
    o("\t\t\t);")
    o("\t\t\tname = SsyncIOSUITests;")
    o("\t\t\tproductName = SsyncIOSUITests;")
    o(f"\t\t\tproductReference = {product_uitest} /* SsyncIOSUITests.xctest */;")
    o("\t\t\tproductType = \"com.apple.product-type.bundle.ui-testing\";")
    o("\t\t};")
    o("/* End PBXNativeTarget section */")
    o("")

    # ---- project ------------------------------------------------------------
    o("/* Begin PBXProject section */")
    o(f"\t\t{project_id} /* Project object */ = {{")
    o("\t\t\tisa = PBXProject;")
    o("\t\t\tattributes = {")
    o("\t\t\t\tBuildIndependentTargetsInParallel = 1;")
    o("\t\t\t\tLastSwiftUpdateCheck = 1500;")
    o("\t\t\t\tLastUpgradeCheck = 1500;")
    o("\t\t\t};")
    o(f"\t\t\tbuildConfigurationList = {cfgl_proj} /* Build configuration list for PBXProject \"SsyncIOS\" */;")
    o("\t\t\tcompatibilityVersion = \"Xcode 14.0\";")
    o("\t\t\tdevelopmentRegion = en;")
    o("\t\t\thasScannedForEncodings = 0;")
    o("\t\t\tknownRegions = (")
    o("\t\t\t\ten,")
    o("\t\t\t\tth,")
    o("\t\t\t\tBase,")
    o("\t\t\t);")
    o(f"\t\t\tmainGroup = {main_group};")
    o(f"\t\t\tpackageReferences = (")
    o(f"\t\t\t\t{pkg_ref} /* XCLocalSwiftPackageReference \"SsyncIOSKit\" */,")
    o("\t\t\t);")
    o(f"\t\t\tproductRefGroup = {products_group} /* Products */;")
    o("\t\t\tprojectDirPath = \"\";")
    o("\t\t\tprojectRoot = \"\";")
    o("\t\t\ttargets = (")
    o(f"\t\t\t\t{target_app} /* SsyncIOS */,")
    o(f"\t\t\t\t{target_itest} /* SsyncIOSIntegrationTests */,")
    o(f"\t\t\t\t{target_uitest} /* SsyncIOSUITests */,")
    o("\t\t\t);")
    o("\t\t};")
    o("/* End PBXProject section */")
    o("")

    # ---- resources / sources ------------------------------------------------
    o("/* Begin PBXResourcesBuildPhase section */")
    o(f"\t\t{phases['app_resources']} /* Resources */ = {{")
    o("\t\t\tisa = PBXResourcesBuildPhase;")
    o("\t\t\tbuildActionMask = 2147483647;")
    o("\t\t\tfiles = (")
    for (r, bf, _ref) in app_res_bf:
        o(f"\t\t\t\t{bf} /* {r} in Resources */,")
    o("\t\t\t);")
    o("\t\t\trunOnlyForDeploymentPostprocessing = 0;")
    o("\t\t};")
    o("/* End PBXResourcesBuildPhase section */")
    o("")
    o("/* Begin PBXSourcesBuildPhase section */")
    for key, refs in (("app_sources", app_src_bf), ("itest_sources", itest_src_bf), ("uitest_sources", uitest_src_bf)):
        o(f"\t\t{phases[key]} /* Sources */ = {{")
        o("\t\t\tisa = PBXSourcesBuildPhase;")
        o("\t\t\tbuildActionMask = 2147483647;")
        o("\t\t\tfiles = (")
        for (s, bf) in refs:
            o(f"\t\t\t\t{bf} /* {s} in Sources */,")
        o("\t\t\t);")
        o("\t\t\trunOnlyForDeploymentPostprocessing = 0;")
        o("\t\t};")
    o("/* End PBXSourcesBuildPhase section */")
    o("")

    # ---- frameworks phases --------------------------------------------------
    o("/* Begin PBXFrameworksBuildPhase section */")
    for key, core_bf in (("app_frameworks", add("bf", "core-app")), ("itest_frameworks", add("bf", "core-itest"))):
        o(f"\t\t{phases[key]} /* Frameworks */ = {{")
        o("\t\t\tisa = PBXFrameworksBuildPhase;")
        o("\t\t\tbuildActionMask = 2147483647;")
        o("\t\t\tfiles = (")
        o(f"\t\t\t\t{core_bf} /* SsyncIOSCore in Frameworks */,")
        o("\t\t\t);")
        o("\t\t\trunOnlyForDeploymentPostprocessing = 0;")
        o("\t\t};")
    o(f"\t\t{phases['uitest_frameworks']} /* Frameworks */ = {{")
    o("\t\t\tisa = PBXFrameworksBuildPhase;")
    o("\t\t\tbuildActionMask = 2147483647;")
    o("\t\t\tfiles = (")
    o("\t\t\t);")
    o("\t\t\trunOnlyForDeploymentPostprocessing = 0;")
    o("\t\t};")
    o("/* End PBXFrameworksBuildPhase section */")
    o("")

    # ---- package references -------------------------------------------------
    o("/* Begin XCLocalSwiftPackageReference section */")
    o(f"\t\t{pkg_ref} /* XCLocalSwiftPackageReference \"SsyncIOSKit\" */ = {{")
    o("\t\t\tisa = XCLocalSwiftPackageReference;")
    o("\t\t\trelativePath = ../SsyncIOSKit;")
    o("\t\t};")
    o("/* End XCLocalSwiftPackageReference section */")
    o("")
    o("/* Begin XCSwiftPackageProductDependency section */")
    for key in ("core-app", "core-itest"):
        o(f"\t\t{add('pkgprod', key)} /* SsyncIOSCore */ = {{")
        o("\t\t\tisa = XCSwiftPackageProductDependency;")
        o("\t\t\tproductName = SsyncIOSCore;")
        o("\t\t};")
    o("/* End XCSwiftPackageProductDependency section */")
    o("")

    # ---- build configurations ----------------------------------------------
    proj_settings_common = """\
\t\t\t\tALWAYS_SEARCH_USER_PATHS = NO;
\t\t\t\tCLANG_ENABLE_MODULES = YES;
\t\t\t\tCLANG_ENABLE_OBJC_ARC = YES;
\t\t\t\tENABLE_STRICT_OBJC_MSGSEND = YES;
\t\t\t\tGCC_NO_COMMON_BLOCKS = YES;
\t\t\t\tIPHONEOS_DEPLOYMENT_TARGET = 17.0;
\t\t\t\tSDKROOT = iphoneos;
\t\t\t\t\"EXCLUDED_ARCHS[sdk=iphonesimulator*]\" = x86_64;
\t\t\t\tSWIFT_VERSION = 5.0;"""

    o("/* Begin XCBuildConfiguration section */")
    o(f"\t\t{cfg_proj_debug} /* Debug */ = {{")
    o("\t\t\tisa = XCBuildConfiguration;")
    o("\t\t\tbuildSettings = {")
    o(proj_settings_common)
    o("\t\t\t\tDEBUG_INFORMATION_FORMAT = dwarf;")
    o("\t\t\t\tENABLE_TESTABILITY = YES;")
    o("\t\t\t\tGCC_OPTIMIZATION_LEVEL = 0;")
    o("\t\t\t\tGCC_PREPROCESSOR_DEFINITIONS = (")
    o("\t\t\t\t\t\"DEBUG=1\",")
    o("\t\t\t\t\t\"$(inherited)\",")
    o("\t\t\t\t);")
    o("\t\t\t\tONLY_ACTIVE_ARCH = YES;")
    o("\t\t\t\tSWIFT_ACTIVE_COMPILATION_CONDITIONS = \"DEBUG $(inherited)\";")
    o("\t\t\t\tSWIFT_OPTIMIZATION_LEVEL = \"-Onone\";")
    o("\t\t\t};")
    o("\t\t\tname = Debug;")
    o("\t\t};")
    o(f"\t\t{cfg_proj_release} /* Release */ = {{")
    o("\t\t\tisa = XCBuildConfiguration;")
    o("\t\t\tbuildSettings = {")
    o(proj_settings_common)
    o("\t\t\t\tDEBUG_INFORMATION_FORMAT = \"dwarf-with-dsym\";")
    o("\t\t\t\tSWIFT_COMPILATION_MODE = wholemodule;")
    o("\t\t\t};")
    o("\t\t\tname = Release;")
    o("\t\t};")

    app_settings = """\
\t\t\t\tASSETCATALOG_COMPILER_APPICON_NAME = AppIcon;
\t\t\t\tCODE_SIGN_STYLE = Automatic;
\t\t\t\tCURRENT_PROJECT_VERSION = 1;
\t\t\t\tDEVELOPMENT_TEAM = \"\";
\t\t\t\tENABLE_DEBUG_DYLIB = NO;
\t\t\t\tENABLE_PREVIEWS = NO;
\t\t\t\tGENERATE_INFOPLIST_FILE = NO;
\t\t\t\tINFOPLIST_FILE = SsyncIOS/Info.plist;
\t\t\t\tLD_RUNPATH_SEARCH_PATHS = (
\t\t\t\t\t\"$(inherited)\",
\t\t\t\t\t\"@executable_path/Frameworks\",
\t\t\t\t);
\t\t\t\tMARKETING_VERSION = 1.0;
\t\t\t\tPRODUCT_BUNDLE_IDENTIFIER = io.acaz.ssync.ios;
\t\t\t\tPRODUCT_NAME = "$(TARGET_NAME)";
\t\t\t\tSUPPORTED_PLATFORMS = \"iphoneos iphonesimulator\";
\t\t\t\tSWIFT_EMIT_LOC_STRINGS = YES;
\t\t\t\tTARGETED_DEVICE_FAMILY = \"1,2\";"""
    for cfg, name in ((cfg_app_debug, "Debug"), (cfg_app_release, "Release")):
        o(f"\t\t{cfg} /* {name} */ = {{")
        o("\t\t\tisa = XCBuildConfiguration;")
        o("\t\t\tbuildSettings = {")
        o(app_settings)
        if cfg == cfg_app_release:
            o('\t\t\t\tEXCLUDED_SOURCE_FILE_NAMES = "FakeVaultClient.swift";')
        o("\t\t\t};")
        o(f"\t\t\tname = {name};")
        o("\t\t};")

    itest_settings = """\
\t\t\t\tBUNDLE_LOADER = "$(TEST_HOST)";
\t\t\t\tCODE_SIGN_STYLE = Automatic;
\t\t\t\tGENERATE_INFOPLIST_FILE = YES;
\t\t\t\tIPHONEOS_DEPLOYMENT_TARGET = 17.0;
\t\t\t\tPRODUCT_BUNDLE_IDENTIFIER = io.acaz.ssync.SsyncIOSIntegrationTests;
\t\t\t\tPRODUCT_NAME = "$(TARGET_NAME)";
\t\t\t\tSUPPORTED_PLATFORMS = \"iphoneos iphonesimulator\";
\t\t\t\tSWIFT_EMIT_LOC_STRINGS = NO;
\t\t\t\tTARGETED_DEVICE_FAMILY = 1;
\t\t\t\tTEST_HOST = "$(BUILT_PRODUCTS_DIR)/SsyncIOS.app/$(BUNDLE_EXECUTABLE_FOLDER_PATH)/SsyncIOS";"""
    for cfg, name in ((cfg_itest_debug, "Debug"), (cfg_itest_release, "Release")):
        o(f"\t\t{cfg} /* {name} */ = {{")
        o("\t\t\tisa = XCBuildConfiguration;")
        o("\t\t\tbuildSettings = {")
        o(itest_settings)
        o("\t\t\t};")
        o(f"\t\t\tname = {name};")
        o("\t\t};")

    uitest_settings = """\
\t\t\t\tCODE_SIGN_STYLE = Automatic;
\t\t\t\tGENERATE_INFOPLIST_FILE = YES;
\t\t\t\tIPHONEOS_DEPLOYMENT_TARGET = 17.0;
\t\t\t\tPRODUCT_BUNDLE_IDENTIFIER = io.acaz.ssync.SsyncIOSUITests;
\t\t\t\tPRODUCT_NAME = "$(TARGET_NAME)";
\t\t\t\tSUPPORTED_PLATFORMS = \"iphoneos iphonesimulator\";
\t\t\t\tSWIFT_EMIT_LOC_STRINGS = NO;
\t\t\t\tTARGETED_DEVICE_FAMILY = 1;
\t\t\t\tTEST_TARGET_NAME = SsyncIOS;"""
    for cfg, name in ((cfg_uitest_debug, "Debug"), (cfg_uitest_release, "Release")):
        o(f"\t\t{cfg} /* {name} */ = {{")
        o("\t\t\tisa = XCBuildConfiguration;")
        o("\t\t\tbuildSettings = {")
        o(uitest_settings)
        o("\t\t\t};")
        o(f"\t\t\tname = {name};")
        o("\t\t};")
    o("/* End XCBuildConfiguration section */")
    o("")

    o("/* Begin XCConfigurationList section */")
    for cfgl, debug, release, label in (
        (cfgl_proj, cfg_proj_debug, cfg_proj_release, "PBXProject \"SsyncIOS\""),
        (cfgl_app, cfg_app_debug, cfg_app_release, "PBXNativeTarget \"SsyncIOS\""),
        (cfgl_itest, cfg_itest_debug, cfg_itest_release, "PBXNativeTarget \"SsyncIOSIntegrationTests\""),
        (cfgl_uitest, cfg_uitest_debug, cfg_uitest_release, "PBXNativeTarget \"SsyncIOSUITests\""),
    ):
        o(f"\t\t{cfgl} /* Build configuration list for {label} */ = {{")
        o("\t\t\tisa = XCConfigurationList;")
        o("\t\t\tbuildConfigurations = (")
        o(f"\t\t\t\t{debug} /* Debug */,")
        o(f"\t\t\t\t{release} /* Release */,")
        o("\t\t\t);")
        o("\t\t\tdefaultConfigurationIsVisible = 0;")
        o("\t\t\tdefaultConfigurationName = Release;")
        o("\t\t};")
    o("/* End XCConfigurationList section */")
    o("\t};")
    o(f"\trootObject = {project_id} /* Project object */;")
    o("}")
    return "\n".join(lines) + "\n"


SCHEME = """<?xml version="1.0" encoding="UTF-8"?>
<Scheme LastUpgradeVersion = "1500" version = "1.7">
   <BuildAction parallelizeBuildables = "YES" buildImplicitDependencies = "YES">
      <BuildActionEntries>
         <BuildActionEntry buildForTesting = "YES" buildForRunning = "YES" buildForProfiling = "YES" buildForArchiving = "YES" buildForAnalyzing = "YES">
            <BuildableReference BuildableIdentifier = "primary" BlueprintIdentifier = "{target_app}" BuildableName = "SsyncIOS.app" BlueprintName = "SsyncIOS" ReferencedContainer = "container:SsyncIOS.xcodeproj"/>
         </BuildActionEntry>
         <BuildActionEntry buildForTesting = "YES" buildForRunning = "NO" buildForProfiling = "NO" buildForArchiving = "NO" buildForAnalyzing = "NO">
            <BuildableReference BuildableIdentifier = "primary" BlueprintIdentifier = "{target_itest}" BuildableName = "SsyncIOSIntegrationTests.xctest" BlueprintName = "SsyncIOSIntegrationTests" ReferencedContainer = "container:SsyncIOS.xcodeproj"/>
         </BuildActionEntry>
         <BuildActionEntry buildForTesting = "YES" buildForRunning = "NO" buildForProfiling = "NO" buildForArchiving = "NO" buildForAnalyzing = "NO">
            <BuildableReference BuildableIdentifier = "primary" BlueprintIdentifier = "{target_uitest}" BuildableName = "SsyncIOSUITests.xctest" BlueprintName = "SsyncIOSUITests" ReferencedContainer = "container:SsyncIOS.xcodeproj"/>
         </BuildActionEntry>
      </BuildActionEntries>
   </BuildAction>
   <TestAction buildConfiguration = "Debug" selectedDebuggerIdentifier = "Xcode.DebuggerFoundation.Debugger.LLDB" selectedLauncherIdentifier = "Xcode.DebuggerFoundation.Launcher.LLDB" shouldUseLaunchSchemeArgsEnv = "YES">
      <Testables>
         <TestableReference skipped = "NO">
            <BuildableReference BuildableIdentifier = "primary" BlueprintIdentifier = "{target_itest}" BuildableName = "SsyncIOSIntegrationTests.xctest" BlueprintName = "SsyncIOSIntegrationTests" ReferencedContainer = "container:SsyncIOS.xcodeproj"/>
         </TestableReference>
         <TestableReference skipped = "NO">
            <BuildableReference BuildableIdentifier = "primary" BlueprintIdentifier = "{target_uitest}" BuildableName = "SsyncIOSUITests.xctest" BlueprintName = "SsyncIOSUITests" ReferencedContainer = "container:SsyncIOS.xcodeproj"/>
         </TestableReference>
      </Testables>
   </TestAction>
   <LaunchAction buildConfiguration = "Debug" selectedDebuggerIdentifier = "Xcode.DebuggerFoundation.Debugger.LLDB" selectedLauncherIdentifier = "Xcode.DebuggerFoundation.Launcher.LLDB" launchStyle = "0" useCustomWorkingDirectory = "NO" ignoresPersistentStateOnLaunch = "NO" debugDocumentVersioning = "YES" debugServiceExtension = "internal" allowLocationSimulation = "YES">
      <BuildableProductRunnable runnableDebuggingMode = "0">
         <BuildableReference BuildableIdentifier = "primary" BlueprintIdentifier = "{target_app}" BuildableName = "SsyncIOS.app" BlueprintName = "SsyncIOS" ReferencedContainer = "container:SsyncIOS.xcodeproj"/>
      </BuildableProductRunnable>
   </LaunchAction>
   <ProfileAction buildConfiguration = "Release" shouldUseLaunchSchemeArgsEnv = "YES" savedToolIdentifier = "" useCustomWorkingDirectory = "NO" debugDocumentVersioning = "YES">
      <BuildableProductRunnable runnableDebuggingMode = "0">
         <BuildableReference BuildableIdentifier = "primary" BlueprintIdentifier = "{target_app}" BuildableName = "SsyncIOS.app" BlueprintName = "SsyncIOS" ReferencedContainer = "container:SsyncIOS.xcodeproj"/>
      </BuildableProductRunnable>
   </ProfileAction>
   <AnalyzeAction buildConfiguration = "Debug"/>
   <ArchiveAction buildConfiguration = "Release" revealArchiveInOrganizer = "YES"/>
</Scheme>
"""


def main() -> int:
    pbx = build()
    os.makedirs(PROJ_DIR, exist_ok=True)
    pbx_path = os.path.join(PROJ_DIR, "project.pbxproj")
    with open(pbx_path, "w") as fh:
        fh.write(pbx)
    scheme_dir = os.path.join(PROJ_DIR, "xcshareddata", "xcschemes")
    os.makedirs(scheme_dir, exist_ok=True)
    with open(os.path.join(scheme_dir, "SsyncIOS.xcscheme"), "w") as fh:
        fh.write(SCHEME.format(
            target_app=oid("target", "app"),
            target_itest=oid("target", "itest"),
            target_uitest=oid("target", "uitest"),
        ))
    print(f"wrote {pbx_path}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
