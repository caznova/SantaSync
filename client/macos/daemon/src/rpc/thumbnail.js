// Run in an isolated macOS ImageIO process. Only stdin is a source descriptor;
// neither a local path nor a vault credential is passed to the image decoder.
ObjC.import('AppKit');
ObjC.import('ImageIO');
ObjC.import('CoreGraphics');
function run() {
    const data = $.NSFileHandle.fileHandleWithStandardInput.readDataToEndOfFile;
    if (!data || data.length === 0 || data.length > 134217728) return;
    const kShouldCache = ObjC.castRefToObject($.kCGImageSourceShouldCache);
    const kFromImageAlways = ObjC.castRefToObject($.kCGImageSourceCreateThumbnailFromImageAlways);
    const kWithTransform = ObjC.castRefToObject($.kCGImageSourceCreateThumbnailWithTransform);
    const kMaxPixelSize = ObjC.castRefToObject($.kCGImageSourceThumbnailMaxPixelSize);
    const kLossyQuality = ObjC.castRefToObject($.kCGImageDestinationLossyCompressionQuality);

    const srcOpts = $.NSMutableDictionary.alloc.init;
    srcOpts.setObjectForKey($(false), kShouldCache);
    const source = $.CGImageSourceCreateWithData(data, srcOpts);
    if (!source || $.CGImageSourceGetCount(source) < 1) return;

    const options = $.NSMutableDictionary.alloc.init;
    options.setObjectForKey($(false), kShouldCache);
    options.setObjectForKey($(true), kFromImageAlways);
    options.setObjectForKey($(true), kWithTransform);
    options.setObjectForKey($(512), kMaxPixelSize);
    let image = $.CGImageSourceCreateThumbnailAtIndex(source, 0, options);
    if (!image) image = $.CGImageSourceCreateImageAtIndex(source, 0, srcOpts);
    if (!image) return;

    const srcW = $.CGImageGetWidth(image);
    const srcH = $.CGImageGetHeight(image);
    if (srcW <= 0 || srcH <= 0) return;
    const maxSide = Math.max(srcW, srcH);
    const scale = maxSide > 512 ? (512.0 / maxSide) : 1.0;
    const w = Math.max(1, Math.round(srcW * scale));
    const h = Math.max(1, Math.round(srcH * scale));

    // Normalize CMYK, YCCK, 16-bit, monochrome, and wide-gamut / GainMap JPEGs to 8-bit sRGB <= 512px.
    const cs = $.CGColorSpaceCreateWithName($.kCGColorSpaceSRGB);
    const ctx = $.CGBitmapContextCreate(null, w, h, 8, w * 4, cs, $.kCGImageAlphaNoneSkipLast);
    if (ctx) {
        $.CGContextSetInterpolationQuality(ctx, $.kCGInterpolationHigh);
        $.CGContextDrawImage(ctx, $.CGRectMake(0, 0, w, h), image);
        const normalized = $.CGBitmapContextCreateImage(ctx);
        if (normalized) image = normalized;
    }

    const qualities = [0.82, 0.68, 0.52, 0.38];
    for (let i = 0; i < qualities.length; i++) {
        const out = $.NSMutableData.alloc.init;
        const dest = $.CGImageDestinationCreateWithData(out, $('public.jpeg'), 1, null);
        if (!dest) break;
        const props = $.NSMutableDictionary.alloc.init;
        props.setObjectForKey($(qualities[i]), kLossyQuality);
        $.CGImageDestinationAddImage(dest, image, props);
        if ($.CGImageDestinationFinalize(dest) && out.length > 0 && out.length <= 1048576) {
            return [w, h, ObjC.unwrap(out.base64EncodedStringWithOptions(0))].join(' ');
        }
    }
}
