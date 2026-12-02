import Darwin
import Dispatch
import SwiftUI
import UIKit

@MainActor
private enum Fixture {
    enum Mode: String {
        case uikit
        case swiftui
    }

    static var mode: Mode = .uikit

    static func configure() {
        var requested = ProcessInfo.processInfo.environment["SINGLEAPP_MODE"] ?? "uikit"
        var arguments = CommandLine.arguments.dropFirst().makeIterator()
        while let argument = arguments.next() {
            if argument == "--mode" {
                guard let value = arguments.next() else {
                    log("invalid_mode", "expected=uikit|swiftui")
                    exit(64)
                }
                requested = value
            } else if argument.hasPrefix("--mode=") {
                requested = String(argument.dropFirst("--mode=".count))
            }
        }
        guard let selected = Mode(rawValue: requested) else {
            log("invalid_mode", "expected=uikit|swiftui")
            exit(64)
        }
        mode = selected
    }

    static func log(_ event: String, _ details: String = "") {
        let line = "[singleapp] uptime_ns=\(DispatchTime.now().uptimeNanoseconds) mode=\(mode.rawValue) event=\(event) \(details)\n"
        line.withCString { bytes in
            _ = Darwin.write(STDERR_FILENO, bytes, strlen(bytes))
        }
    }
}

#if SWIFTUI_APP
@main
@MainActor
struct SingleSwiftUIApp: App {
    init() {
        Fixture.mode = .swiftui
        Fixture.log("main", "lifecycle=swiftui")
    }

    var body: some Scene {
        WindowGroup {
            CounterView()
        }
    }
}
#else
@main
@MainActor
enum SingleAppMain {
    static func main() {
        Fixture.configure()
        Fixture.log("main")
        UIApplicationMain(CommandLine.argc, CommandLine.unsafeArgv, nil, NSStringFromClass(AppDelegate.self))
    }
}
#endif

final class AppDelegate: UIResponder, UIApplicationDelegate {
    func application(_ application: UIApplication,
                     didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]?) -> Bool {
        Fixture.log("did_finish_launching")
        return true
    }

    func application(_ application: UIApplication,
                     configurationForConnecting connectingSceneSession: UISceneSession,
                     options: UIScene.ConnectionOptions) -> UISceneConfiguration {
        Fixture.log("scene_configuration", "session=\(connectingSceneSession.persistentIdentifier)")
        return UISceneConfiguration(name: "Default", sessionRole: connectingSceneSession.role)
    }
}

final class SceneDelegate: UIResponder, UIWindowSceneDelegate {
    var window: UIWindow?

    func scene(_ scene: UIScene,
               willConnectTo session: UISceneSession,
               options connectionOptions: UIScene.ConnectionOptions) {
        Fixture.log("scene_will_connect", "session=\(session.persistentIdentifier)")
        guard let windowScene = scene as? UIWindowScene else { return }
        let window = UIWindow(windowScene: windowScene)
        switch Fixture.mode {
        case .uikit:
            window.rootViewController = CounterViewController()
        case .swiftui:
            window.rootViewController = UIHostingController(rootView: CounterView())
        }
        self.window = window
        window.makeKeyAndVisible()
        Fixture.log("window_visible", "hidden=\(window.isHidden) key=\(window.isKeyWindow)")
    }

    func sceneWillEnterForeground(_ scene: UIScene) {
        Fixture.log("scene_will_enter_foreground", "state=\(scene.activationState.rawValue)")
    }

    func sceneDidBecomeActive(_ scene: UIScene) {
        Fixture.log("scene_did_become_active", "state=\(scene.activationState.rawValue)")
    }

    func sceneWillResignActive(_ scene: UIScene) {
        Fixture.log("scene_will_resign_active", "state=\(scene.activationState.rawValue)")
    }

    func sceneDidEnterBackground(_ scene: UIScene) {
        Fixture.log("scene_did_enter_background", "state=\(scene.activationState.rawValue)")
    }

    func sceneDidDisconnect(_ scene: UIScene) {
        Fixture.log("scene_did_disconnect")
    }
}

final class CounterViewController: UIViewController {
    private let counterLabel = UILabel()
    private var count = 0

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .systemBackground
        let title = UILabel()
        title.text = "UIKit Counter"
        title.font = .preferredFont(forTextStyle: .title1)
        title.adjustsFontForContentSizeCategory = true
        title.accessibilityIdentifier = "singleapp.title"
        counterLabel.text = "Count: 0"
        counterLabel.font = .preferredFont(forTextStyle: .title2)
        counterLabel.adjustsFontForContentSizeCategory = true
        counterLabel.accessibilityIdentifier = "singleapp.counter"
        counterLabel.accessibilityLabel = "Count"
        counterLabel.accessibilityValue = "0"

        var configuration = UIButton.Configuration.filled()
        configuration.title = "Increment"
        let button = UIButton(configuration: configuration, primaryAction: UIAction { [weak self] _ in
            guard let self else { return }
            count += 1
            counterLabel.text = "Count: \(count)"
            counterLabel.accessibilityValue = String(count)
            Fixture.log("counter", "value=\(count) source=button")
        })
        button.accessibilityIdentifier = "singleapp.increment"
        let stack = UIStackView(arrangedSubviews: [title, counterLabel, button])
        stack.axis = .vertical
        stack.alignment = .center
        stack.spacing = 24
        stack.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(stack)
        NSLayoutConstraint.activate([
            stack.centerXAnchor.constraint(equalTo: view.safeAreaLayoutGuide.centerXAnchor),
            stack.centerYAnchor.constraint(equalTo: view.safeAreaLayoutGuide.centerYAnchor),
            stack.leadingAnchor.constraint(greaterThanOrEqualTo: view.safeAreaLayoutGuide.leadingAnchor, constant: 20),
            stack.trailingAnchor.constraint(lessThanOrEqualTo: view.safeAreaLayoutGuide.trailingAnchor, constant: -20),
        ])
        Fixture.log("counter", "value=0 source=initial")
    }

    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        Fixture.log("view_appeared", "value=\(count)")
    }
}

private struct CounterView: View {
    @State private var count = 0
    @Environment(\.scenePhase) private var scenePhase

    var body: some View {
        VStack(spacing: 24) {
            Text("SwiftUI Counter")
                .font(.title)
                .accessibilityIdentifier("singleapp.title")
            Text("Count: \(count)")
                .font(.title2)
                .accessibilityIdentifier("singleapp.counter")
                .accessibilityLabel("Count")
                .accessibilityValue(String(count))
            Button("Increment") {
                count += 1
                Fixture.log("counter", "value=\(count) source=button")
            }
            .buttonStyle(.borderedProminent)
            .accessibilityIdentifier("singleapp.increment")
        }
        .padding(20)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .onAppear {
            Fixture.log("view_appeared", "value=\(count)")
        }
        .onChange(of: count) {
            Fixture.log("state_updated", "value=\(count)")
        }
        .onChange(of: scenePhase) {
            Fixture.log("scene_phase", "phase=\(scenePhase)")
        }
    }
}
