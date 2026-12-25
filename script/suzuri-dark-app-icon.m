// Gives the compiled app icon (AppIcon.car) a light pebble for macOS's dark icon
// style, without Xcode.
//
//   clang -fobjc-arc -framework Foundation -lcompression \
//     script/suzuri-dark-app-icon.m -o /tmp/suzuri-dark-app-icon
//   /tmp/suzuri-dark-app-icon crates/zed/resources/AppIcon.car \
//     crates/zed/resources/AppIcon.icon/Assets/pebble-dark.svg /tmp/AppIcon.car
//   cp /tmp/AppIcon.car crates/zed/resources/AppIcon.car
//
// Only actool, which ships with full Xcode, can compile AppIcon.icon. With Xcode,
// use the actool command in script/bundle-mac instead: icon.json names the same
// dark image. This tool makes the equivalent change to an already compiled catalog
// through CoreUI, the private macOS framework that reads and writes those files.
// It depends on undocumented formats, so it checks every assumption and stops
// rather than write a guess.

#import <Foundation/Foundation.h>
#import <compression.h>
#import <dlfcn.h>

@interface NSObject (CoreUICatalog)
- (instancetype)initWithPath:(NSString *)path forWriting:(BOOL)writing;
- (const uint32_t *)keyFormat;
- (NSData *)assetForKey:(NSData *)key;
- (BOOL)setAsset:(NSData *)asset forKey:(NSData *)key;
- (BOOL)writeToDisk;
@end

// The attributes that make up a record's key, in the order this catalog stores them:
// appearance, localization, element, part, size, identifier, dimension 2, layer, scale.
static const uint32_t kKeyFormat[] = {7, 13, 1, 2, 3, 17, 9, 11, 12};
enum { kKeyLength = sizeof(kKeyFormat) / sizeof(kKeyFormat[0]) };

enum {
    kDarkAppearance = 1,
    kElement = 85,
    kVectorPart = 181,
    kGroupPart = 246,
    kPebble = 42748,      // "AppIcon_Assets/pebble"
    kPebbleGroup = 55059, // "AppIcon/Group"
    kDarkPebble = 42749,  // new; any identifier the catalog does not use
};

// Offsets into a record. The header holds the payload's length, and the payload
// follows the header and its variable-length attribute list.
enum { kAttributesLengthOffset = 0xa8, kPayloadLengthOffset = 0xb4, kHeaderLength = 0xb8 };

static void fail(NSString *message) {
    fprintf(stderr, "error: %s\n", message.UTF8String);
    exit(1);
}

static NSData *recordKey(uint16_t appearance, uint16_t part, uint16_t identifier) {
    uint16_t key[kKeyLength] = {appearance, 0, kElement, part, 0, identifier, 0, 0, 1};
    return [NSData dataWithBytes:key length:sizeof(key)];
}

// A copy of the existing pebble record whose payload is the new SVG.
static NSData *vectorRecord(NSData *template, NSData *svg) {
    uint32_t attributesLength;
    [template getBytes:&attributesLength range:NSMakeRange(kAttributesLengthOffset, 4)];
    NSUInteger payloadOffset = kHeaderLength + attributesLength;
    // Payload: "DWAR" tag, compression flag, data length, data.
    if (template.length < payloadOffset + 12 ||
        memcmp((const char *)template.bytes + payloadOffset, "DWAR", 4) != 0)
        fail(@"the pebble record does not have the expected layout");

    NSMutableData *compressed = [NSMutableData dataWithLength:svg.length + 4096];
    uint32_t length = (uint32_t)compression_encode_buffer(
        compressed.mutableBytes, compressed.length, svg.bytes, svg.length, NULL, COMPRESSION_LZFSE);
    if (length == 0) fail(@"could not compress the SVG");
    compressed.length = length;

    NSMutableData *record = [[template subdataWithRange:NSMakeRange(0, payloadOffset + 8)] mutableCopy];
    [record appendBytes:&length length:4];
    [record appendData:compressed];
    uint32_t payloadLength = length + 12;
    [record replaceBytesInRange:NSMakeRange(kPayloadLengthOffset, 4) withBytes:&payloadLength];
    return record;
}

// A copy of the dark group that draws the dark pebble instead of the shared one.
static NSData *darkGroupRecord(NSData *group) {
    // The group refers to its image by (attribute, value) pairs, ending in the identifier.
    const uint16_t oldReference[] = {1, kElement, 2, kVectorPart, 17, kPebble};
    const uint16_t newReference[] = {1, kElement, 2, kVectorPart, 17, kDarkPebble};
    NSRange everything = NSMakeRange(0, group.length);
    NSData *newBytes = [NSData dataWithBytes:newReference length:sizeof(newReference)];
    // Already changed by an earlier run: keep it, so a new SVG can be put in.
    if ([group rangeOfData:newBytes options:0 range:everything].location != NSNotFound) return group;

    NSRange found = [group rangeOfData:[NSData dataWithBytes:oldReference length:sizeof(oldReference)]
                               options:0
                                 range:everything];
    if (found.location == NSNotFound) fail(@"the dark group does not refer to the pebble");
    NSMutableData *record = [group mutableCopy];
    [record replaceBytesInRange:found withBytes:newReference];
    return record;
}

int main(int argc, const char **argv) {
    @autoreleasepool {
        if (argc != 4) fail(@"usage: suzuri-dark-app-icon <in.car> <dark.svg> <out.car>");
        NSString *output = @(argv[3]);
        NSData *svg = [NSData dataWithContentsOfFile:@(argv[2])];
        if (!svg) fail(@"could not read the SVG");
        NSError *error;
        // Work on a copy, so a failure never damages the original catalog.
        if (![NSFileManager.defaultManager copyItemAtPath:@(argv[1]) toPath:output error:&error])
            fail(error.localizedDescription);

        if (!dlopen("/System/Library/PrivateFrameworks/CoreUI.framework/CoreUI", RTLD_NOW))
            fail(@"could not load CoreUI");
        id catalog = [[NSClassFromString(@"CUIMutableCommonAssetStorage") alloc] initWithPath:output forWriting:YES];
        if (!catalog) fail(@"could not open the catalog");

        // keyFormat is {tag, version, count, attributes[count]}.
        const uint32_t *format = [catalog keyFormat];
        if (!format || format[2] != kKeyLength || memcmp(format + 3, kKeyFormat, sizeof(kKeyFormat)) != 0)
            fail(@"the catalog's key format has changed");

        NSData *pebble = [catalog assetForKey:recordKey(0, kVectorPart, kPebble)];
        NSData *groupKey = recordKey(kDarkAppearance, kGroupPart, kPebbleGroup);
        NSData *group = [catalog assetForKey:groupKey];
        if (!pebble || !group) fail(@"the catalog has no pebble or no dark group");

        if (![catalog setAsset:vectorRecord(pebble, svg)
                        forKey:recordKey(0, kVectorPart, kDarkPebble)] ||
            ![catalog setAsset:darkGroupRecord(group) forKey:groupKey] || ![catalog writeToDisk])
            fail(@"could not write the catalog");
    }
    return 0;
}
