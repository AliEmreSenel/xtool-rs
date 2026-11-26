#import <UIKit/UIKit.h>
@interface AppDelegate : UIResponder <UIApplicationDelegate>
@property (strong, nonatomic) UIWindow *window;
@end
@implementation AppDelegate
- (BOOL)application:(UIApplication *)app didFinishLaunchingWithOptions:(NSDictionary *)opts {
    self.window = [[UIWindow alloc] initWithFrame:[[UIScreen mainScreen] bounds]];
    UILabel *label = [[UILabel alloc] initWithFrame:self.window.bounds];
    label.text = [NSString stringWithFormat:@"Hello from iOS %@", [[UIDevice currentDevice] systemVersion]];
    label.textAlignment = NSTextAlignmentCenter;
    UIViewController *root = [[UIViewController alloc] init];
    root.view = label;
    self.window.rootViewController = root;
    [self.window makeKeyAndVisible];
    NSLog(@"launched on %@", [[UIDevice currentDevice] model]);
    return YES;
}
@end
int main(int argc, char *argv[]) {
    @autoreleasepool { return UIApplicationMain(argc, argv, nil, NSStringFromClass([AppDelegate class])); }
}
