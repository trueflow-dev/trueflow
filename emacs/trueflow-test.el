;;; trueflow-test.el --- ERT tests for trueflow.el  -*- lexical-binding: t; -*-

(require 'ert)
(require 'cl-lib)

(unless (require 'magit-section nil 'noerror)
  (require 'eieio)
  (defclass magit-section () ())
  (define-derived-mode magit-section-mode special-mode "Magit Section")
  (defvar magit-root-section nil)
  (defmacro magit-insert-section (_section &rest body)
    `(progn ,@body))
  (defmacro magit-insert-section-body (&rest body)
    `(progn ,@body))
  (defmacro magit-insert-heading (&rest body)
    `(progn ,@body))
  (defun magit-section-update-highlight () nil)
  (defun magit-current-section () nil)
  (provide 'magit-section))

(require 'trueflow)

(defun trueflow-test--make-executable (dir relative-path)
  "Create an executable file under DIR at RELATIVE-PATH and return its path."
  (let ((path (expand-file-name relative-path dir)))
    (make-directory (file-name-directory path) t)
    (with-temp-file path
      (insert "#!/bin/sh\nexit 0\n"))
    (set-file-modes path #o755)
    path))

(defun trueflow-test--block (hash)
  "Return a minimal review block for HASH."
  `((hash . ,hash)
    (content . ,(format "fn %s() {}\n" hash))
    (start_line . 3)
    (end_line . 3)
    (kind . "function")
    (file . "src/lib.rs")))

(defun trueflow-test--scan-data (hashes)
  "Return scan data containing HASHES in order."
  (list
   `((path . "src/lib.rs")
     (blocks . ,(mapcar #'trueflow-test--block hashes)))))

(defun trueflow-test--review-items (hashes)
  "Return review items annotated like `trueflow-review-start'."
  (mapcar #'trueflow-test--block hashes))

(defun trueflow-test--kill-buffers (&rest buffers)
  "Kill each live buffer or buffer name in BUFFERS."
  (dolist (buf buffers)
    (let ((live (and buf (get-buffer buf))))
      (when live
        (kill-buffer live)))))

(defun trueflow-test--mark-at-point-args (block)
  "Run `trueflow-approve-at-point' on BLOCK and return the recorded CLI args."
  (let (mark-args)
    (cl-letf (((symbol-function 'magit-current-section)
               (lambda () (make-instance 'trueflow-block)))
              ((symbol-function 'trueflow--section-value) (lambda (_) block))
              ((symbol-function 'trueflow-refresh) #'ignore)
              ((symbol-function 'trueflow--run-command)
               (lambda (args)
                 (setq mark-args args)
                 "")))
      (trueflow-approve-at-point))
    mark-args))

(defun trueflow-test--exercise-focus-action (action-fn)
  "Run ACTION-FN and return (MARK-ARGS OPENED REVIEW-INDEX REVIEW-HASHES)."
  (let* ((initial-hashes '("a" "b" "c"))
         (remaining-hashes '("b" "c"))
         (initial-scan (trueflow-test--scan-data initial-hashes))
         (remaining-scan (trueflow-test--scan-data remaining-hashes))
         (status-buf (generate-new-buffer " *trueflow-test-status*"))
         (focus-buf (generate-new-buffer " *trueflow-test-focus*"))
         mark-args
         opened)
    (unwind-protect
        (progn
          (with-current-buffer status-buf
            (trueflow-mode)
            (setq-local trueflow-last-scan-data initial-scan)
            (setq-local trueflow-review-items
                        (trueflow-test--review-items initial-hashes))
            (setq-local trueflow-review-index 0))
          (with-current-buffer focus-buf
            (trueflow-focus-mode)
            (setq-local trueflow-focus-current-block (trueflow-test--block "a"))
            (setq-local trueflow-focus-status-buffer status-buf))
          (cl-letf (((symbol-function 'magit-current-section) (lambda () nil))
                    ((symbol-function 'trueflow--run-command)
                     (lambda (args)
                       (setq mark-args args)
                       ""))
                    ((symbol-function 'trueflow-refresh)
                     (lambda ()
                       (setq trueflow-last-scan-data remaining-scan)))
                    ((symbol-function 'trueflow--fetch-subblocks) (lambda (&rest _) nil))
                    ((symbol-function 'trueflow-focus-open)
                     (lambda (block _status-buf current-idx total-count)
                       (setq opened (list (alist-get 'hash block) current-idx total-count)))))
            (with-current-buffer focus-buf
              (funcall action-fn)))
          (list mark-args
                opened
                (with-current-buffer status-buf trueflow-review-index)
                (with-current-buffer status-buf
                  (mapcar (lambda (block) (alist-get 'hash block))
                          trueflow-review-items))))
      (kill-buffer status-buf)
      (kill-buffer focus-buf))))


(ert-deftest trueflow-root-falls-back-to-current-directory-outside-vcs ()
  "`trueflow-root' should work outside git/VCS repositories."
  (let* ((dir (file-name-as-directory (make-temp-file "trueflow-root-" t)))
         (default-directory dir))
    (cl-letf (((symbol-function 'vc-root-dir) (lambda () nil))
              ((symbol-function 'magit-toplevel) (lambda (&optional _) nil))
              ((symbol-function 'locate-dominating-file)
               (lambda (&rest _) nil)))
      (should (equal (trueflow-root) dir)))))

(ert-deftest trueflow-resolve-executable-accepts-absolute-paths ()
  "Absolute executable paths should be used directly."
  (let* ((dir (make-temp-file "trueflow-exec-" t))
         (path (trueflow-test--make-executable dir "bin/trueflow"))
         (trueflow-executable path)
         (trueflow-allow-repo-local-executable nil))
    (cl-letf (((symbol-function 'trueflow-root) (lambda (&optional _) dir))
              ((symbol-function 'executable-find) (lambda (&rest _) nil)))
      (should (equal (trueflow--resolve-executable) path)))))

(ert-deftest trueflow-resolve-executable-accepts-relative-paths-with-separators ()
  "Relative executable paths containing separators should be treated as paths."
  (let* ((dir (file-name-as-directory (make-temp-file "trueflow-exec-" t)))
         (default-directory dir)
         (path (trueflow-test--make-executable dir "bin/trueflow"))
         (trueflow-executable "./bin/trueflow")
         (trueflow-allow-repo-local-executable nil))
    (cl-letf (((symbol-function 'trueflow-root) (lambda (&optional _) dir))
              ((symbol-function 'executable-find) (lambda (&rest _) nil)))
      (should (equal (trueflow--resolve-executable) path)))))

(ert-deftest trueflow-resolve-executable-uses-executable-find-for-bare-commands ()
  "Bare command names should resolve through `executable-find'."
  (let ((trueflow-executable "trueflow-custom")
        (trueflow-allow-repo-local-executable nil))
    (cl-letf (((symbol-function 'trueflow-root) (lambda (&optional _) "/tmp/trueflow/"))
              ((symbol-function 'executable-find)
               (lambda (command)
                 (and (equal command "trueflow-custom")
                      "/usr/local/bin/trueflow-custom"))))
      (should (equal (trueflow--resolve-executable)
                     "/usr/local/bin/trueflow-custom")))))

(ert-deftest trueflow-resolve-executable-ignores-repo-local-build-by-default ()
  "Repo-local binaries should not be auto-executed unless explicitly enabled."
  (let* ((root (file-name-as-directory (make-temp-file "trueflow-repo-" t)))
         (_repo-bin (trueflow-test--make-executable root "trueflow/target/debug/trueflow"))
         (default-directory root)
         (trueflow-executable "trueflow")
         (trueflow-allow-repo-local-executable nil))
    (cl-letf (((symbol-function 'trueflow-root) (lambda (&optional _) root))
              ((symbol-function 'executable-find) (lambda (&rest _) nil)))
      (should-error (trueflow--resolve-executable)))))

(ert-deftest trueflow-resolve-executable-allows-repo-local-build-when-opted-in ()
  "Repo-local binaries should be usable when explicitly enabled."
  (let* ((root (file-name-as-directory (make-temp-file "trueflow-repo-" t)))
         (repo-bin (trueflow-test--make-executable root "trueflow/target/debug/trueflow"))
         (default-directory root)
         (trueflow-executable "trueflow")
         (trueflow-allow-repo-local-executable t))
    (cl-letf (((symbol-function 'trueflow-root) (lambda (&optional _) root))
              ((symbol-function 'executable-find) (lambda (&rest _) nil)))
      (should (equal (trueflow--resolve-executable) repo-bin)))))

(ert-deftest trueflow-review-header-lines-show-semantic-identity ()
  "Review headers should expose the path, declaration, hash, and subblock kind."
  (let ((block '((hash . "a85ccbc912345678")
                 (content . "#[derive(Debug, Clone)]\nstruct Config {\n    name: String,\n}\n")
                 (start_line . 0)
                 (end_line . 3)
                 (kind . "struct")
                 (file . "./example_repos/all_languages/main.rs")))
        (subblocks '(((kind . "CodeParagraph")))))
    (cl-letf (((symbol-function 'trueflow-root) (lambda (&optional _) "/repo/")))
      (let* ((lines (trueflow--review-header-lines block subblocks))
             (rendered (mapconcat #'identity lines "\n")))
        (should (string-match-p "example_repos/all_languages/main\\.rs" rendered))
        (should-not (string-match-p "/repo/" rendered))
        (should (string-match-p "struct Config" rendered))
        (should (string-match-p "a85ccbc9" rendered))
        (should (string-match-p "CodeParagraph" rendered))))))

(ert-deftest trueflow-focus-actions-mark-and-refresh-without-skipping-next-item ()
  "Approve and reject should send distinct verdicts and open the next item."
  (dolist (case '((trueflow-focus-approve "approved")
                  (trueflow-focus-reject "rejected")))
    (pcase-let ((`(,mark-args ,opened ,review-index ,review-hashes)
                  (trueflow-test--exercise-focus-action (car case))))
      (should (equal mark-args
                     (list "mark" "--fingerprint" "a" "--verdict" (cadr case)
                           "--path" "src/lib.rs" "--line" "3")))
      (should (equal opened '("b" 1 2)))
      (should (= review-index 0))
      (should (equal review-hashes '("b" "c"))))))

(ert-deftest trueflow-focus-comment-callback-refreshes-without-skipping-next-item ()
  "Comment follow-up should advance to the next refreshed item, not skip it."
  (let* ((initial-hashes '("a" "b" "c"))
         (remaining-hashes '("b" "c"))
         (initial-scan (trueflow-test--scan-data initial-hashes))
         (remaining-scan (trueflow-test--scan-data remaining-hashes))
         (status-buf (generate-new-buffer " *trueflow-test-status*"))
         (focus-buf (generate-new-buffer " *trueflow-test-focus*"))
         (comment-buf nil)
         opened)
    (unwind-protect
        (progn
          (with-current-buffer status-buf
            (trueflow-mode)
            (setq-local trueflow-last-scan-data initial-scan)
            (setq-local trueflow-review-items
                        (trueflow-test--review-items initial-hashes))
            (setq-local trueflow-review-index 0))
          (with-current-buffer focus-buf
            (trueflow-focus-mode)
            (setq-local trueflow-focus-current-block (trueflow-test--block "a"))
            (setq-local trueflow-focus-status-buffer status-buf))
          (cl-letf (((symbol-function 'pop-to-buffer)
                     (lambda (buffer &rest _)
                       (setq comment-buf buffer)
                       (set-buffer buffer)
                       buffer))
                    ((symbol-function 'trueflow-refresh)
                     (lambda ()
                       (setq trueflow-last-scan-data remaining-scan)))
                    ((symbol-function 'trueflow--fetch-subblocks) (lambda (&rest _) nil))
                    ((symbol-function 'trueflow-focus-open)
                     (lambda (block _status-buf current-idx total-count)
                       (setq opened (list (alist-get 'hash block) current-idx total-count)))))
            (with-current-buffer focus-buf
              (trueflow-focus-comment))
            (with-current-buffer comment-buf
              (funcall trueflow-comment-after-commit-function)))
          (should (equal opened '("b" 1 2)))
          (with-current-buffer status-buf
            (should (= trueflow-review-index 0))
            (should (equal (mapcar (lambda (block) (alist-get 'hash block))
                                   trueflow-review-items)
                           '("b" "c")))))
      (trueflow-test--kill-buffers comment-buf status-buf focus-buf))))

(ert-deftest trueflow-mark-at-point-passes-path-and-line ()
  "Status-buffer marks should identify the reviewed occurrence."
  (let ((block '((hash . "h")
                 (content . "fn h() {}\n")
                 (start_line . 7)
                 (end_line . 7)
                 (kind . "function")
                 (file . "src/a.rs"))))
    (should (equal (trueflow-test--mark-at-point-args block)
                   '("mark" "--fingerprint" "h" "--verdict" "approved"
                     "--path" "src/a.rs" "--line" "7")))))

(ert-deftest trueflow-mark-at-point-reviews-a-deleted-block-as-its-deletion ()
  "A block `review --json' lists as deleted is reviewed as its deletion by HEAD's changes."
  (let ((block '((hash . "h")
                 (content . "fn h() {}\n")
                 (start_line . 7)
                 (end_line . 7)
                 (kind . "function")
                 (change . "deleted")
                 (file . "src/a.rs"))))
    (should (equal (trueflow-test--mark-at-point-args block)
                   '("mark" "--fingerprint" "h" "--verdict" "approved"
                     "--path" "src/a.rs" "--line" "7" "--deleted-in" "HEAD")))))

(ert-deftest trueflow-review-items-and-sections-share-file-annotation ()
  "Status sections and review items should carry the block's file path."
  (let ((block '((hash . "h") (start_line . 2))))
    (should (equal (alist-get 'file (trueflow--annotate-block "src/a.rs" block))
                   "src/a.rs"))
    (should-not (alist-get 'file block))
    (should (equal (mapcar (lambda (item) (alist-get 'file item))
                           (trueflow--review-items-from-scan-data
                            (trueflow-test--scan-data '("a" "b"))))
                   '("src/lib.rs" "src/lib.rs")))))

(ert-deftest trueflow-subdivide-at-point-opens-focus ()
  "Splitting a status-buffer block should open the focus view on its parts."
  (let ((block '((hash . "parent")
                 (content . "fn parent() {}\n")
                 (start_line . 4)
                 (end_line . 4)
                 (kind . "function")
                 (file . "src/a.rs")))
        (status-buf (generate-new-buffer " *trueflow-test-status*")))
    (unwind-protect
        (cl-letf (((symbol-function 'magit-current-section)
                   (lambda () (make-instance 'trueflow-block)))
                  ((symbol-function 'trueflow--section-value) (lambda (_) block))
                  ((symbol-function 'trueflow-root) (lambda (&optional _) "/repo/"))
                  ((symbol-function 'trueflow--run-command)
                   (lambda (_args)
                     '(((hash . "child")
                        (content . "child_body();\n")
                        (start_line . 4)
                        (end_line . 4)
                        (kind . "CodeParagraph"))))))
          (with-current-buffer status-buf
            (trueflow-mode)
            (trueflow-subdivide-at-point))
          (with-current-buffer "*trueflow-focus*"
            (should (eq trueflow-focus-status-buffer status-buf))
            (should (string-match-p "child_body" (buffer-string)))))
      (trueflow-test--kill-buffers "*trueflow-focus*" status-buf))))

(ert-deftest trueflow-focus-subblock-verdicts-refresh-status-not-focus ()
  "Marking a sub-block in the split view refreshes the status buffer.
The focus buffer keeps showing the split parent instead of a status view."
  (let* ((parent (trueflow-test--block "parent"))
         (child '((hash . "child")
                  (content . "child_body();\n")
                  (start_line . 3)
                  (end_line . 3)
                  (kind . "CodeParagraph")
                  (file . "src/lib.rs")))
         (scan (trueflow-test--scan-data '("parent" "other"))))
    (dolist (case '((trueflow-focus-approve "approved")
                    (trueflow-focus-reject "rejected")))
      (let ((status-buf (generate-new-buffer " *trueflow-test-status*"))
            refreshed-in
            mark-args)
        (unwind-protect
            (cl-letf (((symbol-function 'magit-current-section)
                       (lambda () (make-instance 'trueflow-block)))
                      ((symbol-function 'trueflow--section-value) (lambda (_) child))
                      ((symbol-function 'trueflow-refresh)
                       (lambda ()
                         (setq refreshed-in (current-buffer))
                         (setq trueflow-last-scan-data scan)))
                      ((symbol-function 'trueflow--run-command)
                       (lambda (args)
                         (if (equal (car args) "mark")
                             (progn (setq mark-args args) "")
                           (list child)))))
              (with-current-buffer status-buf
                (trueflow-mode)
                (setq-local trueflow-last-scan-data scan)
                (trueflow-focus-open parent status-buf)
                (trueflow-focus-subdivide))
              (with-current-buffer "*trueflow-focus*"
                (funcall (car case)))
              (should (equal mark-args
                             (list "mark" "--fingerprint" "child" "--verdict" (cadr case)
                                   "--path" "src/lib.rs" "--line" "3")))
              (should (eq refreshed-in status-buf))
              (with-current-buffer "*trueflow-focus*"
                (should (eq major-mode 'trueflow-focus-mode))
                (should (equal (alist-get 'hash trueflow-focus-current-block) "parent"))
                (should (string-match-p "child_body" (buffer-string)))))
          (trueflow-test--kill-buffers "*trueflow-focus*" status-buf))))))

(ert-deftest trueflow-comment-commit-runs-after-commit-callback ()
  "Committing a comment should mark it and refresh the focus session."
  (let* ((status-buf (generate-new-buffer " *trueflow-test-status*"))
         (focus-buf (generate-new-buffer " *trueflow-test-focus*"))
         (remaining-scan (trueflow-test--scan-data '("b" "c")))
         mark-args
         opened)
    (unwind-protect
        (progn
          (with-current-buffer status-buf
            (trueflow-mode)
            (setq-local trueflow-last-scan-data (trueflow-test--scan-data '("a" "b" "c")))
            (setq-local trueflow-review-items (trueflow-test--review-items '("a" "b" "c")))
            (setq-local trueflow-review-index 0))
          (switch-to-buffer focus-buf)
          (trueflow-focus-mode)
          (setq-local trueflow-focus-current-block (trueflow-test--block "a"))
          (setq-local trueflow-focus-status-buffer status-buf)
          (cl-letf (((symbol-function 'trueflow--run-command)
                     (lambda (args)
                       (setq mark-args args)
                       ""))
                    ((symbol-function 'trueflow-refresh)
                     (lambda ()
                       (setq trueflow-last-scan-data remaining-scan)))
                    ((symbol-function 'trueflow-focus-open)
                     (lambda (block _status-buf current-idx total-count)
                       (setq opened (list (alist-get 'hash block) current-idx total-count)))))
            (trueflow-focus-comment)
            (should (eq major-mode 'trueflow-comment-mode))
            (goto-char (point-max))
            (insert "looks off")
            (trueflow-comment-commit))
          (should (equal mark-args
                         '("mark" "--fingerprint" "a" "--verdict" "comment"
                           "--path" "src/lib.rs" "--line" "3" "--note" "looks off")))
          (should (equal opened '("b" 1 2))))
      (trueflow-test--kill-buffers "*trueflow-comment*" status-buf focus-buf))))

(ert-deftest trueflow-run-command-reports-stderr-without-writing-repo-files ()
  "Failed commands should surface stdout and stderr in the error.
They must not create `*trueflow-log*' in the repo."
  (let* ((root (file-name-as-directory (make-temp-file "trueflow-repo-" t)))
         (exe (expand-file-name "fail.sh" root))
         (trueflow-executable exe))
    (with-temp-file exe
      (insert "#!/bin/sh\necho partial\necho boom >&2\nexit 1\n"))
    (set-file-modes exe #o755)
    (cl-letf (((symbol-function 'trueflow-root) (lambda (&optional _) root)))
      (let ((err (should-error (trueflow--run-command '("mark")))))
        (should (string-match-p "boom" (error-message-string err)))
        (should (string-match-p "partial" (error-message-string err)))))
    (should-not (file-exists-p (expand-file-name "*trueflow-log*" root)))))

(ert-deftest trueflow-insert-content-renders-leading-markers-as-source ()
  "Review content is raw source, so leading + and - are ordinary text."
  (with-temp-buffer
    (trueflow--insert-content "- item\n+ more\n")
    (should (string-match-p "^ +- item$" (buffer-string)))
    (should (string-match-p "^ +\\+ more$" (buffer-string)))
    (goto-char (point-min))
    (search-forward "item")
    (should (eq (get-text-property (1- (point)) 'face) 'trueflow-code-face))))

(ert-deftest trueflow-split-passes-path-and-line-for-duplicate-blocks ()
  "`trueflow--fetch-subblocks' and `trueflow-focus-subdivide' disambiguate duplicate blocks."
  (let ((block '((hash . "dup")
                 (content . "fn dup() {}\n")
                 (start_line . 4)
                 (end_line . 6)
                 (kind . "function")
                 (file . "src/a.rs")))
        calls)
    (cl-letf (((symbol-function 'trueflow--run-command)
               (lambda (args)
                 (push args calls)
                 nil))
              ((symbol-function 'trueflow-root) (lambda (&optional _) "/repo/")))
      (trueflow--fetch-subblocks block)
      (with-temp-buffer
        (trueflow-focus-mode)
        (setq-local trueflow-focus-current-block block)
        (setq-local trueflow-focus-subblocks nil)
        (trueflow-focus-subdivide)))
    (should (equal (nreverse calls)
                   '(("inspect" "--fingerprint" "dup" "--path" "src/a.rs" "--line" "4" "--split")
                     ("inspect" "--fingerprint" "dup" "--path" "src/a.rs" "--line" "4" "--split"))))))

(ert-deftest trueflow-focus-and-comment-buffers-inherit-status-default-directory ()
  "Global focus and comment buffers must inherit `default-directory' from status buffer."
  (let ((status-buf (generate-new-buffer " *trueflow-test-status*"))
        (block (trueflow-test--block "a"))
        seen-dirs)
    (unwind-protect
        (progn
          (with-current-buffer status-buf
            (trueflow-mode)
            (setq-local default-directory "/repo-two/"))
          (with-current-buffer (get-buffer-create "*trueflow-focus*")
            (setq-local default-directory "/repo-one/"))
          (with-current-buffer (get-buffer-create "*trueflow-comment*")
            (setq-local default-directory "/repo-one/"))
          (cl-letf (((symbol-function 'trueflow--fetch-subblocks)
                     (lambda (_)
                       (push default-directory seen-dirs)
                       nil))
                    ((symbol-function 'trueflow-root) (lambda (&optional dir) (or dir default-directory)))
                    ((symbol-function 'pop-to-buffer)
                     (lambda (buffer &rest _)
                       (set-buffer buffer)
                       buffer)))
            (trueflow-focus-open block status-buf 1 1)
            (should (equal (buffer-local-value 'default-directory (get-buffer "*trueflow-focus*"))
                           "/repo-two/"))
            (with-current-buffer "*trueflow-focus*"
              (trueflow-focus-comment))
            (should (equal (buffer-local-value 'default-directory (get-buffer "*trueflow-comment*"))
                           "/repo-two/")))
          (should (equal seen-dirs '("/repo-two/"))))
      (trueflow-test--kill-buffers "*trueflow-focus*" "*trueflow-comment*" status-buf))))

(ert-deftest trueflow-focus-comment-targets-subblock-at-point-and-preserves-split-view ()
  "Commenting on a sub-block in split focus view marks the sub-block and keeps split view."
  (let* ((parent (trueflow-test--block "parent"))
         (child '((hash . "child")
                  (content . "child_body();\n")
                  (start_line . 9)
                  (end_line . 10)
                  (kind . "CodeParagraph")
                  (file . "src/lib.rs")))
         (scan (trueflow-test--scan-data '("parent" "other")))
         (status-buf (generate-new-buffer " *trueflow-test-status*"))
         mark-args)
    (unwind-protect
        (cl-letf (((symbol-function 'magit-current-section)
                   (lambda () (make-instance 'trueflow-block)))
                  ((symbol-function 'trueflow--section-value) (lambda (_) child))
                  ((symbol-function 'trueflow-refresh)
                   (lambda ()
                     (setq trueflow-last-scan-data scan)))
                  ((symbol-function 'trueflow--run-command)
                   (lambda (args)
                     (if (equal (car args) "mark")
                         (progn (setq mark-args args) "")
                       (list child)))))
          (with-current-buffer status-buf
            (trueflow-mode)
            (setq-local trueflow-last-scan-data scan)
            (trueflow-focus-open parent status-buf)
            (trueflow-focus-subdivide))
          (with-current-buffer "*trueflow-focus*"
            (trueflow-focus-comment))
          (with-current-buffer "*trueflow-comment*"
            (goto-char (point-max))
            (insert "subblock note")
            (trueflow-comment-commit))
          (should (equal mark-args
                         '("mark" "--fingerprint" "child" "--verdict" "comment"
                           "--path" "src/lib.rs" "--line" "9" "--note" "subblock note")))
          (with-current-buffer "*trueflow-focus*"
            (should (eq major-mode 'trueflow-focus-mode))
            (should (equal (alist-get 'hash trueflow-focus-current-block) "parent"))
            (should (string-match-p "child_body" (buffer-string)))))
      (trueflow-test--kill-buffers "*trueflow-comment*" "*trueflow-focus*" status-buf))))

(ert-deftest trueflow-edit-and-dispatch-commands-work-in-focus-and-status-views ()
  "Visiting files and transient dispatch commands work in `trueflow-focus-mode'."
  (let* ((dir (file-name-as-directory (make-temp-file "trueflow-edit-" t)))
         (file-path (expand-file-name "src/lib.rs" dir))
         (block '((hash . "a")
                  (content . "fn a() {}\n")
                  (start_line . 2)
                  (end_line . 3)
                  (kind . "function")
                  (file . "src/lib.rs")))
         visited-buf)
    (make-directory (file-name-directory file-path) t)
    (with-temp-file file-path
      (insert "line1\nline2\nfn a() {}\n"))
    (unwind-protect
        (progn
          (with-temp-buffer
            (trueflow-focus-mode)
            (setq-local default-directory dir)
            (setq-local trueflow-focus-current-block block)
            (cl-letf (((symbol-function 'trueflow-root) (lambda (&optional _) dir))
                      ((symbol-function 'magit-current-section) (lambda () nil)))
              (trueflow-edit-at-point)
              (setq visited-buf (current-buffer))
              (should (equal (expand-file-name buffer-file-name)
                             (expand-file-name file-path)))
              (should (= (line-number-at-pos) 3))))
          (pcase-let ((`(,mark-args ,opened ,_idx ,_hashes)
                        (trueflow-test--exercise-focus-action #'trueflow-approve-at-point)))
            (should (equal mark-args
                           '("mark" "--fingerprint" "a" "--verdict" "approved"
                             "--path" "src/lib.rs" "--line" "3")))
            (should (equal opened '("b" 1 2)))))
      (when (buffer-live-p visited-buf)
        (kill-buffer visited-buf)))))

(ert-deftest trueflow-status-renders-1-based-lines-and-reviewed-vs-remaining-counts ()
  "Status view shows 1-based line spans and reviewed vs remaining block counts."
  (let ((scan-3 (list `((path . "src/lib.rs")
                        (blocks . ,(list '((hash . "a123456789")
                                           (content . "fn a() {}\n")
                                           (start_line . 0)
                                           (end_line . 3)
                                           (kind . "function"))
                                         (trueflow-test--block "b")
                                         (trueflow-test--block "c"))))))
        (scan-2 (trueflow-test--scan-data '("b" "c")))
        (current-scan nil))
    (setq current-scan scan-3)
    (with-temp-buffer
      (trueflow-mode)
      (setq-local default-directory "/repo/")
      (cl-letf (((symbol-function 'trueflow--run-command)
                 (lambda (_args) current-scan)))
        (trueflow-refresh)
        (should (string-match-p "0 reviewed, 3 remaining" (buffer-string)))
        (goto-char (point-min))
        (search-forward "src/lib.rs")
        (when (fboundp 'magit-section-show)
          (magit-section-show (magit-current-section)))
        (should (string-match-p "L1-L3 (a1234567" (buffer-string)))
        (setq current-scan scan-2)
        (trueflow-refresh)
        (should (string-match-p "1 reviewed, 2 remaining" (buffer-string)))
        (setq current-scan nil)
        (trueflow-refresh)
        (should (string-match-p "All clear! No unreviewed changes found (3 reviewed)" (buffer-string)))))))
