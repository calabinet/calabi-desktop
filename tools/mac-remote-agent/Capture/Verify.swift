import Foundation
import OpenDirectory

/// `calabi-capture --verify ACCOUNT`: reads one line from standard input (the account's password),
/// asks the system's account directory whether it is right, prints one word and exits. This is how
/// the daemon checks the password a controller gives before anything is done with it, in every
/// state of the Mac (logged in, locked, at the login window). The password comes in on standard
/// input, never on a command line, is never written anywhere and is wiped before exit.
///   ok     the password is right
///   bad    the account does not exist or the password is wrong
///   error  the directory could not be asked
func runVerify(account: String) -> Never {
    var secret = readLineFromStandardInput(limit: 1024)
    defer { secret = Array(repeating: 0, count: secret.count) }
    guard !account.isEmpty, account.utf8.count <= 64, !secret.isEmpty,
          let password = String(bytes: secret, encoding: .utf8) else {
        print("bad"); exit(1)
    }
    do {
        let node = try ODNode(session: ODSession.default(), type: ODNodeType(kODNodeTypeAuthentication))
        // An account the directory does not know comes back as an error without a code: not a password.
        guard let record = try? node.record(withRecordType: kODRecordTypeUsers, name: account, attributes: nil) else {
            print("bad"); exit(1)
        }
        try record.verifyPassword(password)
        print("ok"); exit(0)
    } catch {
        let e = error as NSError
        // Wrong password, unknown account, a locked or disabled account: all "bad" to the caller.
        let badCodes: Set<Int> = [
            Int(kODErrorCredentialsInvalid.rawValue), Int(kODErrorCredentialsAccountNotFound.rawValue),
            Int(kODErrorCredentialsAccountDisabled.rawValue), Int(kODErrorCredentialsAccountLocked.rawValue),
            Int(kODErrorCredentialsAccountInactive.rawValue), Int(kODErrorCredentialsPasswordExpired.rawValue),
            Int(kODErrorRecordNoLongerExists.rawValue),
        ]
        if e.domain == "com.apple.OpenDirectory" && badCodes.contains(e.code) { print("bad"); exit(1) }
        FileHandle.standardError.write("verify: \(e.domain) \(e.code)\n".data(using: .utf8)!)
        print("error"); exit(2)
    }
}

private func readLineFromStandardInput(limit: Int) -> [UInt8] {
    var out: [UInt8] = []
    while out.count < limit {
        var byte: UInt8 = 0
        if read(0, &byte, 1) != 1 || byte == 10 { break }
        if byte != 13 { out.append(byte) }
    }
    return out
}
