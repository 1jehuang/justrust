#import <XCTest/XCTest.h>
#include "answer.h"

@interface MacSmokeTests : XCTestCase
@end

@implementation MacSmokeTests
- (void)testAnswer {
    XCTAssertEqual(smoke_add(19, 23), 42);
    XCTAssertEqual(smoke_add(-1, 1), 0);
}
@end
