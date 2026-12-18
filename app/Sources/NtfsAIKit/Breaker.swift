import Foundation

/// Circuit breakers: what the app does by itself, with nobody asking, has a limit. What a person
/// presses never waits for one.

/// Lets something happen `limit` times within `window` seconds. One more, and it rests for `rest`
/// seconds, then starts over.
public struct Breaker {
    public let limit: Int, window: TimeInterval, rest: TimeInterval
    private var times: [TimeInterval] = []
    private var restUntil: TimeInterval?
    public init(limit: Int, window: TimeInterval, rest: TimeInterval) { self.limit = limit; self.window = window; self.rest = rest }

    /// 0 means go ahead, and counts it. Otherwise: how many seconds to wait first.
    /// `now` must come from a clock that nobody can set back, such as the time since the Mac started.
    public mutating func wait(_ now: TimeInterval) -> TimeInterval {
        if let until = restUntil {
            if now < until { return until - now }
            restUntil = nil; times = []
        }
        times.removeAll { now - $0 >= window }
        guard times.count < limit else { restUntil = now + rest; return rest }
        times.append(now)
        return 0
    }
}

/// Counts starts that did not end well: the app crashed, or it froze the Mac until someone held the
/// power button. After three in a row, a start by macOS does nothing until a person clicks the icon.
public struct StartGuard {
    static let key = "startsThatDidNotLast", limit = 3
    /// A start has gone well after this long, or when the app quits the normal way.
    public static let seconds: TimeInterval = 120
    private let store: UserDefaults
    public init(_ store: UserDefaults) { self.store = store }

    /// Call first thing. True: hold back.
    public func begin(atLogin: Bool) -> Bool {
        let bad = max(0, store.integer(forKey: Self.key))
        store.set(min(bad, Self.limit) + 1, forKey: Self.key)
        store.synchronize()      // before anything that could take the Mac down
        return atLogin && bad >= Self.limit
    }
    public func wentWell() { store.removeObject(forKey: Self.key) }
}
