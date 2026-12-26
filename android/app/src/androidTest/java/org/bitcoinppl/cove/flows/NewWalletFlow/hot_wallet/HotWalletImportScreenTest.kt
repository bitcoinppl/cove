package org.bitcoinppl.cove.flows.NewWalletFlow.hot_wallet

import androidx.compose.ui.test.assertCountEquals
import androidx.compose.ui.test.assertTextContains
import androidx.compose.ui.test.isDialog
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.performTextReplacement
import org.bitcoinppl.cove.AppManager
import org.bitcoinppl.cove.ImportWalletManager
import org.bitcoinppl.cove.test.bootstrapRustRuntimeForUiTest
import org.bitcoinppl.cove.test.coveComposeRule
import org.bitcoinppl.cove.ui.theme.CoveTheme
import org.bitcoinppl.cove_core.ImportType
import org.bitcoinppl.cove_core.NumberOfBip39Words
import org.junit.After
import org.junit.Rule
import org.junit.Test

class HotWalletImportScreenTest {
    @get:Rule
    val compose = coveComposeRule()

    private var manager: ImportWalletManager? = null

    @After
    fun closeManager() {
        manager?.close()
    }

    @Test
    fun pastingWordsWithSurroundingWhitespaceFillsAllFields() {
        bootstrapRustRuntimeForUiTest()
        val importManager = ImportWalletManager()
        manager = importManager

        compose.setContent {
            CoveTheme {
                HotWalletImportScreen(
                    app = AppManager.getInstance(),
                    manager = importManager,
                    numberOfWords = NumberOfBip39Words.TWELVE,
                    importType = ImportType.MANUAL,
                    showNfcAction = false,
                )
            }
        }

        val phrase = "abandon ".repeat(11) + "about"
        compose.onNodeWithTag("hotWalletImport.word.1").performTextReplacement("  $phrase\n")

        compose.onAllNodes(isDialog()).assertCountEquals(0)
        compose.onNodeWithTag("hotWalletImport.word.1").assertTextContains("abandon")
        compose.onNodeWithTag("hotWalletImport.word.12").assertTextContains("about")
    }
}
